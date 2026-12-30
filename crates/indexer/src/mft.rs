//! Indexing an NTFS volume from its master file table.
//!
//! Several workers read consecutive chunks of the table, each with its own handle, and extract
//! names, sizes and dates. Finished chunks are appended to the index in table order, so the
//! result does not depend on timing and little memory is needed beyond the index itself.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io;
use std::ops::Range;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

use rustyseek_core::index::{Full, Key};
use rustyseek_core::time::filetime_to_unix;
use rustyseek_core::{Builder, EntryId, NewEntry, Skip, Unreadable, VolumeIndex, VolumeMeta, flag, name};
use rustyseek_ntfs::mft::Mft;
use rustyseek_ntfs::record::{
    ATTRIBUTE_LIST, DATA, DOS_NAMESPACE, FILE_NAME, FileName, ListEntry, Record, Reference, STANDARD_INFORMATION, StandardInformation,
    parse_attribute_list,
};
use rustyseek_ntfs::runs::Run;
use rustyseek_ntfs::{Error, ReadAt};
use rustyseek_win::{Links, is_away};

use crate::Progress;
use crate::buffer::AlignedBuffer;
use crate::folders::flags_of;

pub(crate) const ROOT_RECORD: u32 = 5;
/// `$Extend` holds internal files such as the change journal. Neither it nor anything inside is
/// visible in Windows.
pub(crate) const EXTEND_RECORD: u32 = 11;
/// The folder in `$Extend` where NTFS keeps what is deleted while in use.
pub(crate) const DELETED: &[u8] = b"$Deleted";
/// Records below this describe the file system itself.
const FIRST_FILE_RECORD: u32 = 16;

fn stopped() -> Error {
    Error::Io(io::ErrorKind::Interrupted.into())
}

#[derive(Clone, Copy, Debug)]
pub struct Settings {
    /// Chunks in flight at the same time.
    pub workers: usize,
    /// Bytes per chunk; a multiple of the largest record size.
    pub chunk: usize,
}

impl Settings {
    /// Solid-state drives are fastest with several requests in flight. A hard disk needs just
    /// enough to have the next request ready when one finishes.
    pub fn for_drive(seeks: Option<bool>) -> Self {
        let cores = std::thread::available_parallelism().map_or(4, |n| n.get());
        match seeks {
            Some(false) => Self { workers: cores.clamp(2, 8), chunk: 1 << 20 },
            _ => Self { workers: 2, chunk: 4 << 20 },
        }
    }
}

/// Reads the whole table. `open` is called once per worker, and again at the end.
pub fn scan<R: ReadAt>(
    open: impl Fn() -> io::Result<R> + Sync,
    meta: VolumeMeta,
    settings: Settings,
    progress: &Progress,
) -> Result<VolumeIndex, Error> {
    /// The table is moved very rarely, and hardly ever twice.
    const ATTEMPTS: usize = 3;
    for _ in 0..ATTEMPTS {
        let mft = Mft::locate(&open()?)?;
        let collector = read_table(&open, &mft, settings, progress)?;
        // Windows can move the table while it is in use, to make the drive faster. Then something
        // else can be where it was. This also makes sure that the drive is still there.
        if Mft::locate(&open()?)?.continues(&mft) {
            return collector.finish(meta).map_err(|Full| Error::Unsupported("too many files"));
        }
    }
    Err(Error::Io(io::Error::other("the file table was moved again and again while it was read")))
}

fn read_table<R: ReadAt>(
    open: &(impl Fn() -> io::Result<R> + Sync),
    mft: &Mft,
    settings: Settings,
    progress: &Progress,
) -> Result<Collector, Error> {
    /// The size of a table is only what the disk claims, so no more memory than for this many files is
    /// set aside before anything has been read.
    const MOST_EXPECTED: u64 = 8 << 20;
    progress.total.store(mft.size, Relaxed);
    progress.done.store(0, Relaxed);
    progress.entries.store(0, Relaxed);
    let mut builder = Builder::new(Key { number: ROOT_RECORD, sequence: ROOT_RECORD as u16 });
    builder.reserve(mft.record_count().min(MOST_EXPECTED) as usize);
    let collector = Mutex::new(Collector { builder, ..Collector::default() });
    let next = AtomicUsize::new(0);

    let work = || -> Result<(), Error> {
        let volume = open()?;
        let mut buffer = AlignedBuffer::new(settings.chunk);
        loop {
            if progress.is_stopped() {
                return Err(stopped());
            }
            let number = next.fetch_add(1, Relaxed);
            let from = number as u64 * settings.chunk as u64;
            if from >= mft.size {
                return Ok(());
            }
            let bytes = buffer.bytes((mft.size - from).min(settings.chunk as u64) as usize);
            let chunk = read_chunk(mft, &volume, from, bytes, progress)?;
            progress.done.fetch_add(bytes.len() as u64, Relaxed);
            progress.entries.fetch_add(chunk.rows.len() as u64, Relaxed);
            collector.lock().unwrap_or_else(|e| e.into_inner()).add(number, chunk).map_err(|Full| Error::Unsupported("too many files"))?;
        }
    };
    std::thread::scope(|scope| {
        let workers: Vec<_> = (0..settings.workers.max(1)).map(|_| scope.spawn(work)).collect();
        workers.into_iter().try_for_each(|w| w.join().unwrap_or(Err(Error::Damaged("the scan stopped unexpectedly"))))
    })?;
    Ok(collector.into_inner().unwrap_or_else(|e| e.into_inner()))
}

/// Where the current state of single files comes from: Windows, or a made-up volume in tests.
pub trait Records {
    /// One file record as it is now. `None` if the number is not in use.
    fn record(&mut self, number: u32) -> Result<Option<Vec<u8>>, Error>;

    /// The beginning of some clusters of the volume: `most` bytes, or a few more.
    fn clusters(&mut self, run: Run, most: usize) -> Result<Vec<u8>, Error>;

    /// When an entry was last added to a folder or removed from it, as a Windows file time, even
    /// if that is not in the folder's record yet. `None` if the folder is gone or not accessible.
    fn folder_date(&mut self, folder: Reference) -> Result<Option<u64>, Error>;

    /// The size and all names of a file. `None` if they are not to be had in this way.
    fn links(&mut self, file: Reference) -> Option<Links>;
}

/// What a file or folder is like now.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct State {
    pub key: Key,
    pub facts: rustyseek_core::Facts,
    /// The folder and name of each hard link, without short 8.3 names.
    pub names: Vec<(Key, Vec<u8>)>,
    /// The list of its records did not fit into them and was read from the disk, because Windows did
    /// not give away the names. NTFS writes there many seconds after a change, so a name can still be
    /// missing.
    pub is_from_disk: bool,
}

impl State {
    pub fn is_dir(&self) -> bool {
        self.facts.flags & flag::DIR != 0
    }
}

/// What a file record is used for.
#[derive(Debug, PartialEq, Eq)]
pub enum Found {
    File(State),
    /// It only has a part of the file with this number.
    PartOf(u32),
    Nothing,
}

/// Reads the state of one file, which can be spread over several records.
pub fn look_up(records: &mut impl Records, number: u32) -> Result<Found, Error> {
    const CHANGING: Error = Error::Damaged("the file kept changing while it was read");
    // If the parts do not fit together, the file has just been changed.
    for _ in 0..4 {
        let Some(mut raw) = records.record(number)? else { return Ok(Found::Nothing) };
        let Some(record) = Record::open_live(&mut raw)? else { return Ok(Found::Nothing) };
        if let Some(base) = record.base {
            return Ok(Found::PartOf(key(base).number));
        }
        let mut chunk = Chunk::default();
        let facts = chunk.add_record(number, &record)?;
        let names = chunk.rows.iter().map(|row| (row.parent, chunk.names[row.name.clone()].to_vec())).collect();
        let mut state = State { key: facts.key, facts: facts.into(), names, is_from_disk: false };
        let Some(Split { parts, mut has_size, .. }) = chunk.split.pop() else { return Ok(Found::File(state)) };
        let mut parts = match parts {
            Some(parts) => parts,
            None => {
                let file = Reference { number: number.into(), sequence: facts.key.sequence };
                if let Some(links) = records.links(file).filter(|links| !state.is_dir() && !links.names.is_empty()) {
                    state.facts.size = links.size;
                    state.names = links.names.into_iter().map(|(folder, name)| (key(Reference::from_raw(folder)), wtf8(&name))).collect();
                    return Ok(Found::File(state));
                }
                state.is_from_disk = true;
                let list = record.attributes().find_map(|a| a.ok().filter(|a| a.kind == ATTRIBUTE_LIST)).ok_or(CHANGING)?;
                other_parts(list.list(|run, most| records.clusters(run, most))?, number)
            }
        };
        for other in parts.iter().map(|(_, other)| *other).collect::<BTreeSet<_>>() {
            let Some(mut raw) = records.record(other)? else { break };
            let Some(part) = Record::open_live(&mut raw)?.filter(|r| r.base.map(key) == Some(state.key)) else { break };
            chunk.add_record(other, &part)?;
        }
        for part in chunk.continuations {
            if part.has_names && parts.remove(&(FILE_NAME, part.number)) {
                state.names.extend(part.names);
            }
            if let Some(size) = part.size
                && parts.remove(&(DATA, part.number))
            {
                has_size = true;
                if !state.is_dir() {
                    state.facts.size = size;
                }
            }
        }
        // An earlier list that was longer is cut off, and the size comes last.
        if parts.is_empty() && (has_size || !state.is_from_disk) {
            return Ok(Found::File(state));
        }
    }
    Err(CHANGING)
}

fn wtf8(name: &[u16]) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(name.len());
    name::push_utf16(&mut bytes, name.iter().copied());
    bytes
}

/// Facts shared by all names of a file.
#[derive(Clone, Copy)]
struct Facts {
    key: Key,
    size: u64,
    modified: u32,
    flags: u8,
    security: u32,
}

impl From<Facts> for rustyseek_core::Facts {
    fn from(facts: Facts) -> Self {
        let Facts { size, modified, flags, security, .. } = facts;
        Self { size, modified, flags, security }
    }
}

struct Row {
    facts: Facts,
    parent: Key,
    /// Position in [`Chunk::names`].
    name: Range<usize>,
}

/// What other records say about a file: names or the size, as the kind of the attribute, and the
/// number of the record.
type Parts = BTreeSet<(u32, u32)>;

/// Which records besides `number` have names or the size, according to the list of its attributes.
fn other_parts(list: Vec<ListEntry>, number: u32) -> Parts {
    list.into_iter()
        .filter(|part| part.kind == FILE_NAME || part.kind == DATA && !part.named && part.first_cluster == 0)
        .map(|part| (part.kind, key(part.record).number))
        .filter(|(_, other)| *other != number)
        .collect()
}

/// A file whose record ran out of space for its attributes. The rest is in other records.
struct Split {
    facts: Facts,
    /// Its names so far, as positions in [`Chunk::rows`] and later in the index.
    rows: Range<usize>,
    /// What is still missing. `None` if the list of parts is not in the record but elsewhere on the
    /// disk. Going there for each of these files would take a hard disk too long.
    parts: Option<Parts>,
    has_size: bool,
}

impl Split {
    /// Whether another record has a part of the file. The same part does not count again.
    fn takes(&mut self, kind: u32, number: u32) -> bool {
        self.parts.as_mut().is_none_or(|parts| parts.remove(&(kind, number)))
    }

    fn is_incomplete(&self) -> bool {
        self.parts.as_ref().map_or(!self.has_size, |parts| !parts.is_empty())
    }
}

/// What another record adds to a split one.
struct Continuation {
    number: u32,
    base: Key,
    size: Option<u64>,
    /// Whether there were any names, even if only short 8.3 ones.
    has_names: bool,
    names: Vec<(Key, Vec<u8>)>,
}

#[derive(Default)]
struct Chunk {
    names: Vec<u8>,
    rows: Vec<Row>,
    split: Vec<Split>,
    continuations: Vec<Continuation>,
    root: Option<Facts>,
    unreadable: Vec<(u32, String)>,
}

/// Reads some records of the table and extracts what the index needs. Whatever cannot be read is
/// noted and does not affect the rest. This only fails if the drive is gone or the scan was stopped.
fn read_chunk(mft: &Mft, volume: &impl ReadAt, from: u64, bytes: &mut [u8], progress: &Progress) -> Result<Chunk, Error> {
    /// Windows goes on writing during a scan. A record that was just being written is complete the
    /// next time, or the time after that.
    const READS: usize = 3;
    /// A failing disk can need many seconds to refuse a read. After this many, the rest of the
    /// chunk is given up.
    const MOST_REFUSED: usize = 64;
    let size = mft.boot.record_size;
    let first = (from / size as u64) as u32;
    let place = |number: u32| (number - first) as usize * size;
    let mut chunk = Chunk::default();
    let mut left: Vec<u32> = (first..first + (bytes.len() / size) as u32).collect();
    for _ in 0..READS {
        let (Some(start), Some(last)) = (left.first(), left.last()) else { break };
        let (start, end) = (place(*start), place(*last) + size);
        let is_readable = match mft.read(volume, from + start as u64, &mut bytes[start..end]) {
            Err(Error::Io(error)) if is_away(&error) => return Err(error.into()),
            result => result.is_ok(),
        };
        if !is_readable {
            Mft::locate(volume)?;
        }
        chunk.unreadable.clear();
        let mut refused = 0;
        for number in std::mem::take(&mut left) {
            let raw = &mut bytes[place(number)..][..size];
            let mut result = if is_readable { chunk.add(number, raw) } else { Err(Error::Damaged("unreadable file record")) };
            if !is_readable && refused < MOST_REFUSED {
                if progress.is_stopped() {
                    return Err(stopped());
                }
                // To get around the unreadable part, every record is read on its own.
                for _ in 0..READS {
                    result = mft.read(volume, from + place(number) as u64, raw).and_then(|()| chunk.add(number, raw));
                    match result {
                        // Windows takes a drive away for a moment to see whether it can be removed. The
                        // files in this part must not be missing just because of that.
                        Err(Error::Io(error)) if is_away(&error) => return Err(error.into()),
                        Ok(()) | Err(Error::Io(_)) => break,
                        Err(_) => {}
                    }
                }
                refused += usize::from(matches!(result, Err(Error::Io(_))));
            }
            if let Err(error) = result {
                chunk.unreadable.push((number, error.to_string()));
            }
        }
        if !is_readable {
            break;
        }
        left.extend(chunk.unreadable.iter().map(|(number, _)| *number));
    }
    Ok(chunk)
}

impl Chunk {
    /// Extracts what the index needs from one raw record. On failure, nothing is added.
    fn add(&mut self, number: u32, raw: &mut [u8]) -> Result<(), Error> {
        if let Some(record) = Record::open(raw)? {
            self.add_record(number, &record)?;
        }
        Ok(())
    }

    fn add_record(&mut self, number: u32, record: &Record) -> Result<Facts, Error> {
        let (first_row, first_byte) = (self.rows.len(), self.names.len());
        let mut facts = Facts {
            key: Key { number, sequence: record.sequence },
            size: 0,
            modified: 0,
            flags: if record.is_dir { flag::DIR } else { 0 },
            security: 0,
        };
        let mut size = None;
        let mut has_names = false;
        // Whether it is split, and the list of its parts if that is in the record.
        let mut list: Option<Option<Parts>> = None;
        let mut read = || -> Result<(), Error> {
            for attribute in record.attributes() {
                let attribute = attribute?;
                let value = || attribute.value().ok_or(Error::Damaged("unreadable attribute"));
                match attribute.kind {
                    STANDARD_INFORMATION => {
                        let info = StandardInformation::parse(value()?)?;
                        facts.modified = filetime_to_unix(info.modified);
                        facts.flags |= flags_of(info.attributes) & !flag::DIR;
                        facts.security = info.security_id;
                    }
                    ATTRIBUTE_LIST => {
                        let lines = attribute.value().map(parse_attribute_list).transpose()?;
                        list = Some(lines.map(|lines| other_parts(lines, number)));
                    }
                    FILE_NAME => {
                        let file_name = FileName::parse(value()?)?;
                        has_names = true;
                        if file_name.namespace != DOS_NAMESPACE {
                            let start = self.names.len();
                            name::push_utf16le(&mut self.names, file_name.name);
                            self.rows.push(Row { facts, parent: key(file_name.parent), name: start..self.names.len() });
                        }
                    }
                    DATA if !attribute.is_named() => {
                        size = attribute.size();
                        // The unnamed stream comes first; nothing after it matters.
                        break;
                    }
                    _ => {}
                }
            }
            Ok(())
        };
        if let Err(error) = read() {
            self.rows.truncate(first_row);
            self.names.truncate(first_byte);
            return Err(error);
        }
        let new_rows = &mut self.rows[first_row..];
        if let Some(base) = record.base {
            let names: Vec<_> = new_rows.iter().map(|row| (row.parent, self.names[row.name.clone()].to_vec())).collect();
            self.rows.truncate(first_row);
            self.names.truncate(first_byte);
            if size.is_some() || has_names {
                self.continuations.push(Continuation { number, base: key(base), size, has_names, names });
            }
            return Ok(facts);
        }
        facts.size = if record.is_dir { 0 } else { size.unwrap_or(0) };
        new_rows.iter_mut().for_each(|row| row.facts = facts);
        // Folders have no size, and some internal files neither.
        let has_size = size.is_some() || record.is_dir || new_rows.iter().any(|row| row.parent.number == EXTEND_RECORD);
        if number == ROOT_RECORD {
            self.root = Some(facts);
        }
        if number < FIRST_FILE_RECORD && number != EXTEND_RECORD {
            self.rows.truncate(first_row);
            self.names.truncate(first_byte);
        } else if let Some(parts) = list {
            self.split.push(Split { facts, rows: first_row..self.rows.len(), parts, has_size });
        }
        Ok(facts)
    }
}

/// Record numbers above 32 bits are rejected when the table is located, so a larger number here
/// comes from damaged data and must not match any folder.
pub(crate) fn key(reference: Reference) -> Key {
    Key { number: u32::try_from(reference.number).unwrap_or(u32::MAX), sequence: reference.sequence }
}

/// Appends chunks to the index in table order, whatever order they arrive in.
struct Collector {
    next: usize,
    waiting: BTreeMap<usize, Chunk>,
    builder: Builder,
    split: HashMap<u32, Split>,
    continuations: Vec<Continuation>,
    unreadable: Vec<(u32, String)>,
    /// The number of [`DELETED`].
    trash: Option<u32>,
}

impl Default for Collector {
    fn default() -> Self {
        Self {
            next: 0,
            waiting: BTreeMap::new(),
            builder: Builder::new(Key { number: ROOT_RECORD, sequence: ROOT_RECORD as u16 }),
            split: HashMap::new(),
            continuations: Vec::new(),
            unreadable: Vec::new(),
            trash: None,
        }
    }
}

impl Collector {
    fn add(&mut self, number: usize, chunk: Chunk) -> Result<(), Full> {
        self.waiting.insert(number, chunk);
        while let Some(chunk) = self.waiting.remove(&self.next) {
            self.next += 1;
            let first = self.builder.len();
            for row in &chunk.rows {
                let name = &chunk.names[row.name.clone()];
                push(&mut self.builder, &row.facts, row.parent, name)?;
                if row.parent.number == EXTEND_RECORD && name == DELETED {
                    self.trash = Some(row.facts.key.number);
                }
            }
            for split in chunk.split {
                let rows = first + split.rows.start..first + split.rows.end;
                self.split.insert(split.facts.key.number, Split { rows, ..split });
            }
            if let Some(root) = chunk.root {
                self.builder.set_root(root.modified, root.security);
            }
            self.continuations.extend(chunk.continuations);
            self.unreadable.extend(chunk.unreadable);
        }
        Ok(())
    }

    fn finish(mut self, meta: VolumeMeta) -> Result<VolumeIndex, Full> {
        // Sizes first: a name and the size it needs can be in different records.
        for part in &self.continuations {
            if let Some(size) = part.size
                && let Some(file) = self.split.get_mut(&part.base.number).filter(|file| file.facts.key == part.base)
                && file.takes(DATA, part.number)
            {
                file.has_size = true;
                if file.facts.flags & flag::DIR == 0 {
                    file.facts.size = size;
                    file.rows.clone().for_each(|entry| self.builder.set_size(entry as EntryId, size));
                }
            }
        }
        for part in &self.continuations {
            if part.has_names
                && let Some(file) = self.split.get_mut(&part.base.number).filter(|file| file.facts.key == part.base)
                && file.takes(FILE_NAME, part.number)
            {
                for (parent, name) in &part.names {
                    push(&mut self.builder, &file.facts, *parent, name)?;
                }
            }
        }
        // Either a part could not be read, or the file was changed while the table was being read.
        let incomplete = self.split.iter().filter(|(_, file)| file.is_incomplete()).map(|(number, _)| *number);
        self.unreadable.extend(incomplete.map(|number| (number, "a part of the file is missing".to_string())));
        self.unreadable.sort();
        let mount = meta.mount.clone();
        let (mut index, lost) = self.builder.finish(meta, Skip { folder: Some(EXTEND_RECORD), trash: self.trash });
        let damaged = self.unreadable.into_iter().map(|(number, reason)| (format!("{mount} file record {number}"), reason, number));
        let lost = lost.into_iter().map(|lost| (format!("{mount}...\\{}", lost.name), "its folder no longer exists".into(), lost.record));
        let all = damaged.chain(lost).map(|(path, reason, record)| Unreadable { path, reason, record: Some(record) });
        index.meta.unreadable.extend(all);
        Ok(index)
    }
}

fn push(builder: &mut Builder, facts: &Facts, parent: Key, name: &[u8]) -> Result<EntryId, Full> {
    let Facts { key, size, modified, flags, security } = *facts;
    builder.push(NewEntry { name, parent, key, size, modified, flags, security })
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use super::*;
    use rustyseek_core::Source;
    use rustyseek_core::synth::Random;
    use rustyseek_ntfs::image::{ImageWriter, Layout, ROOT, RecordWriter, file_name, file_name_utf16, list_entry, standard_information};
    use rustyseek_ntfs::runs::Run;

    const RECORDS: u64 = 4096;
    /// 14 November 2023, 22:13:20 UTC.
    const WHEN: u32 = 1_700_000_000;
    const WHEN_FILETIME: u64 = 116_444_736_000_000_000 + 1_700_000_000 * 10_000_000;

    struct Disk {
        writer: ImageWriter<Cursor<Vec<u8>>>,
        layout: Layout,
        next: u64,
    }

    impl Disk {
        fn new(layout: Layout) -> Self {
            Self { writer: ImageWriter::new(Cursor::new(Vec::new()), RECORDS, layout).unwrap(), layout, next: 24 }
        }

        fn record(&self, number: u64, in_use: bool, is_dir: bool, base: Option<Reference>) -> RecordWriter {
            RecordWriter::new(self.layout.record_size, number as u32, 1, in_use, is_dir, base)
        }

        fn put(&mut self, build: impl FnOnce(&Self, Reference) -> RecordWriter) -> Reference {
            let reference = Reference { number: self.next, sequence: 1 };
            self.next += 1;
            let record = build(self, reference).finish();
            self.writer.put(reference.number, &record).unwrap();
            reference
        }

        fn dir(&mut self, parent: Reference, name: &str, attributes: u32) -> Reference {
            self.put(|disk, me| {
                let mut r = disk.record(me.number, true, true, None);
                r.resident(STANDARD_INFORMATION, None, &standard_information(WHEN_FILETIME, attributes, 500));
                r.resident(FILE_NAME, None, &file_name(parent, name, 1));
                r
            })
        }

        fn file(&mut self, parent: Reference, name: &str, size: u64) -> Reference {
            self.put(|disk, me| {
                let mut r = disk.record(me.number, true, false, None);
                r.resident(STANDARD_INFORMATION, None, &standard_information(WHEN_FILETIME, 0x20, 600));
                r.resident(FILE_NAME, None, &file_name(parent, name, 1));
                r.non_resident(DATA, 0, size, &[Run { start: Some(9), clusters: size.div_ceil(4096).max(1) }]);
                r
            })
        }

        fn image(self) -> Vec<u8> {
            self.writer.finish().unwrap().into_inner()
        }
    }

    fn meta() -> VolumeMeta {
        VolumeMeta::new("test", "X:\\", "NTFS", Source::Mft, 0)
    }

    const SETTINGS: Settings = Settings { workers: 4, chunk: 64 << 10 };

    fn index(image: &Vec<u8>) -> VolumeIndex {
        scan(|| Ok(image), meta(), SETTINGS, &Progress::default()).unwrap()
    }

    fn listing(index: &VolumeIndex) -> Vec<(String, u64)> {
        let mut all: Vec<_> = (1..index.len() as u32).map(|e| (name::display(&index.path(e)).into_owned(), index.size(e))).collect();
        all.sort();
        all
    }

    fn expect(index: &VolumeIndex, expected: &[(&str, u64)]) {
        let expected: Vec<(String, u64)> = expected.iter().map(|(p, s)| (p.to_string(), *s)).collect();
        assert_eq!(listing(index), expected);
    }

    #[test]
    fn a_small_volume() {
        let mut disk = Disk::new(Layout::default());
        let docs = disk.dir(ROOT, "Документы", 0x11);
        let hidden = disk.dir(docs, "secret", 0x12);
        disk.file(docs, "отчёт 🎉.pdf", 5 << 30);
        disk.file(hidden, "keys.txt", 40);
        disk.put(|d, me| {
            // Small files are stored inside their record.
            let mut r = d.record(me.number, true, false, None);
            r.resident(STANDARD_INFORMATION, None, &standard_information(WHEN_FILETIME, 0x26, 0));
            r.resident(FILE_NAME, None, &file_name(docs, "desktop.ini", 3));
            r.resident(DATA, None, &[1; 129]);
            r.resident(DATA, Some("stream"), &[1; 300]);
            r
        });
        // Deleted files stay in the table, marked as unused.
        disk.put(|d, me| {
            let mut r = d.record(me.number, false, false, None);
            r.resident(FILE_NAME, None, &file_name(docs, "deleted.txt", 1));
            r
        });
        let index = index(&disk.image());
        expect(
            &index,
            &[
                ("X:\\Документы", 0),
                ("X:\\Документы\\desktop.ini", 129),
                ("X:\\Документы\\secret", 0),
                ("X:\\Документы\\secret\\keys.txt", 40),
                ("X:\\Документы\\отчёт 🎉.pdf", 5 << 30),
            ],
        );
        assert!(index.meta.unreadable.is_empty(), "{:?}", index.meta.unreadable);
        let find = |wanted: &str| (0..index.len() as u32).find(|e| index.name(*e) == wanted.as_bytes()).unwrap();
        assert_eq!(index.modified(find("keys.txt")), WHEN);
        assert_eq!(index.flags(find("desktop.ini")), flag::HIDDEN | flag::SYSTEM);
        assert_eq!(index.flags(find("secret")), flag::DIR | flag::HIDDEN);
        assert!(index.is_hidden(find("keys.txt")) && !index.is_hidden(find("отчёт 🎉.pdf")));
    }

    #[test]
    fn hard_links_short_names_and_odd_characters() {
        let mut disk = Disk::new(Layout::default());
        let (a, b) = (disk.dir(ROOT, "a", 0), disk.dir(ROOT, "b", 0));
        disk.put(|d, me| {
            let mut r = d.record(me.number, true, false, None);
            r.resident(STANDARD_INFORMATION, None, &standard_information(WHEN_FILETIME, 0, 0));
            r.resident(FILE_NAME, None, &file_name(a, "first name.txt", 1));
            r.resident(FILE_NAME, None, &file_name(a, "FIRSTN~1.TXT", 2));
            r.resident(FILE_NAME, None, &file_name(b, "second name.txt", 0));
            r.resident(DATA, None, &[0; 7]);
            r
        });
        let lone = [0x61, 0xD83D, 0x62];
        disk.put(|d, me| {
            let mut r = d.record(me.number, true, false, None);
            r.resident(FILE_NAME, None, &file_name_utf16(a, &lone, 0));
            r
        });
        let index = index(&disk.image());
        assert_eq!(index.len() - 1, 5);
        let odd = (0..index.len() as u32).find(|e| name::to_utf16(&index.name(*e)) == lone).expect("the odd name is kept exactly");
        assert_eq!(index.path(odd)[..5], *b"X:\\a\\");
        let sizes: Vec<_> = listing(&index).into_iter().filter(|(p, _)| p.ends_with(" name.txt")).collect();
        assert_eq!(sizes, [("X:\\a\\first name.txt".into(), 7), ("X:\\b\\second name.txt".into(), 7)]);
    }

    #[test]
    fn attributes_spread_over_several_records() {
        let mut disk = Disk::new(Layout::default());
        let dir = disk.dir(ROOT, "d", 0);
        // One name here, the size and a second name elsewhere, the continuations coming both
        // before and after the base record.
        let base = Reference { number: disk.next + 1, sequence: 1 };
        let before = disk.put(|d, me| {
            let mut r = d.record(me.number, true, false, Some(base));
            r.non_resident(DATA, 0, 123_456, &[Run { start: Some(50), clusters: 31 }]);
            r
        });
        let after = Reference { number: base.number + 1, sequence: 1 };
        let stale = Reference { number: base.number + 2, sequence: 1 };
        disk.put(|d, me| {
            let mut r = d.record(me.number, true, false, None);
            r.resident(STANDARD_INFORMATION, None, &standard_information(WHEN_FILETIME, 0x2, 0));
            let list = [
                list_entry(FILE_NAME, 0, base.number, 1),
                list_entry(FILE_NAME, 0, after.number, 1),
                list_entry(DATA, 0, before.number, 1),
            ];
            r.resident(ATTRIBUTE_LIST, None, &list.concat());
            r.resident(FILE_NAME, None, &file_name(dir, "one.bin", 1));
            r
        });
        assert_eq!(disk.next, after.number);
        disk.put(|d, me| {
            let mut r = d.record(me.number, true, false, Some(base));
            r.resident(FILE_NAME, None, &file_name(ROOT, "two.bin", 1));
            r.non_resident(DATA, 31, 0, &[Run { start: Some(90), clusters: 5 }]);
            r
        });
        assert_eq!(disk.next, stale.number);
        disk.put(|d, me| {
            // Left over from an earlier file that used the same base record.
            let mut r = d.record(me.number, true, false, Some(Reference { sequence: 77, ..base }));
            r.resident(FILE_NAME, None, &file_name(ROOT, "stale.bin", 1));
            r
        });
        // A folder whose only name is in another record.
        let folder = Reference { number: disk.next, sequence: 1 };
        disk.put(|d, me| {
            let mut r = d.record(me.number, true, true, None);
            r.resident(STANDARD_INFORMATION, None, &standard_information(WHEN_FILETIME, 0, 9));
            r.resident(ATTRIBUTE_LIST, None, &list_entry(FILE_NAME, 0, me.number + 1, 1));
            r
        });
        disk.put(|d, me| {
            let mut r = d.record(me.number, true, true, Some(folder));
            r.resident(FILE_NAME, None, &file_name(ROOT, "far", 1));
            r
        });
        disk.file(folder, "inside.txt", 3);
        let index = index(&disk.image());
        expect(&index, &[("X:\\d", 0), ("X:\\d\\one.bin", 123_456), ("X:\\far", 0), ("X:\\far\\inside.txt", 3), ("X:\\two.bin", 123_456)]);
        let two = (0..index.len() as u32).find(|e| index.name(*e) == b"two.bin").unwrap();
        assert_eq!((index.modified(two), index.flags(two)), (WHEN, flag::HIDDEN));
    }

    /// Records that change: each read returns the next version, and the last one again and again.
    #[derive(Default)]
    struct Changing {
        records: HashMap<u32, Vec<Vec<u8>>>,
        clusters: HashMap<u64, Vec<u8>>,
    }

    impl Records for Changing {
        fn record(&mut self, number: u32) -> Result<Option<Vec<u8>>, Error> {
            let Some(versions) = self.records.get_mut(&number) else { return Ok(None) };
            Ok(Some(if versions.len() > 1 { versions.remove(0) } else { versions[0].clone() }))
        }

        fn clusters(&mut self, run: Run, most: usize) -> Result<Vec<u8>, Error> {
            assert!(most <= 4096);
            Ok(self.clusters[&run.start.unwrap()].clone())
        }

        fn folder_date(&mut self, _: Reference) -> Result<Option<u64>, Error> {
            Ok(None)
        }

        fn links(&mut self, _: Reference) -> Option<Links> {
            None
        }
    }

    #[test]
    fn a_file_is_only_put_together_from_parts_that_belong_together() {
        let me = Reference { number: 40, sequence: 3 };
        let (folder, other_folder) = (Reference { number: 30, sequence: 1 }, Reference { number: 31, sequence: 2 });
        let list = [list_entry(FILE_NAME, 0, 40, 3), list_entry(FILE_NAME, 0, 41, 1), list_entry(DATA, 0, 42, 7)].concat();
        let base = |list: &dyn Fn(&mut RecordWriter)| {
            let mut r = RecordWriter::new(1024, 40, 3, true, false, None);
            r.resident(STANDARD_INFORMATION, None, &standard_information(WHEN_FILETIME, 0x20, 300));
            list(&mut r);
            r.resident(FILE_NAME, None, &file_name(folder, "first", 1));
            r.finish()
        };
        let resident = base(&|r| r.resident(ATTRIBUTE_LIST, None, &list));
        let second_name = |base: Reference| {
            let mut r = RecordWriter::new(1024, 41, 1, true, false, Some(base));
            r.resident(FILE_NAME, None, &file_name(other_folder, "second", 1));
            r.finish()
        };
        let size = {
            let mut r = RecordWriter::new(1024, 42, 7, true, false, Some(me));
            r.non_resident(DATA, 0, 9_999, &[Run { start: Some(5), clusters: 3 }]);
            r.finish()
        };
        let earlier = second_name(Reference { sequence: 2, ..me });
        let table = |base: &Vec<u8>, second: &[&Vec<u8>]| Changing {
            records: [(40, vec![base.clone()]), (41, second.iter().map(|r| (*r).clone()).collect()), (42, vec![size.clone()])].into(),
            clusters: [(77, [list.clone(), vec![0; 4096 - list.len()]].concat())].into(),
        };
        let complete = |found: Found| {
            let Found::File(state) = found else { panic!("{found:?}") };
            assert_eq!((state.key, state.facts.size, state.is_dir()), (key(me), 9_999, false));
            assert_eq!(state.names, [(key(folder), b"first".to_vec()), (key(other_folder), b"second".to_vec())]);
        };

        let mut records = table(&resident, &[&second_name(me)]);
        complete(look_up(&mut records, 40).unwrap());
        // What only holds parts of a file is not a file.
        assert_eq!(look_up(&mut records, 41).unwrap(), Found::PartOf(40));
        assert_eq!(look_up(&mut records, 43).unwrap(), Found::Nothing);
        // The list of parts can be elsewhere on the disk.
        let elsewhere = base(&|r| r.non_resident(ATTRIBUTE_LIST, 0, list.len() as u64, &[Run { start: Some(77), clusters: 1 }]));
        complete(look_up(&mut table(&elsewhere, &[&second_name(me)]), 40).unwrap());
        // The part of an earlier file with the same number: the right one is there a moment later,
        complete(look_up(&mut table(&resident, &[&earlier, &earlier, &second_name(me)]), 40).unwrap());
        // or never.
        assert!(matches!(look_up(&mut table(&resident, &[&earlier]), 40), Err(Error::Damaged(_))));
        // A part that is not there at all.
        let mut incomplete = table(&resident, &[&second_name(me)]);
        incomplete.records.remove(&42);
        assert!(matches!(look_up(&mut incomplete, 40), Err(Error::Damaged(_))));
        // No more is read than the list needs, however long the run is said to be.
        let absurd = base(&|r| r.non_resident(ATTRIBUTE_LIST, 0, list.len() as u64, &[Run { start: Some(77), clusters: 1 << 30 }]));
        complete(look_up(&mut table(&absurd, &[&second_name(me)]), 40).unwrap());
        // A deleted file keeps its record.
        let deleted = RecordWriter::new(1024, 40, 3, false, false, None).finish();
        assert_eq!(look_up(&mut table(&deleted, &[&second_name(me)]), 40).unwrap(), Found::Nothing);
    }

    #[test]
    fn internal_files_are_left_out_and_lost_ones_reported() {
        let mut disk = Disk::new(Layout::default());
        let extend = Reference { number: 11, sequence: 11 };
        let internal = disk.dir(extend, "$RmMetadata", 0x6);
        disk.file(internal, "$TxfLog", 10);
        disk.file(extend, "$UsnJrnl", 10);
        disk.file(ROOT, "$not internal.txt", 1);
        disk.file(Reference { number: 3000, sequence: 1 }, "orphan.txt", 1);
        let index = index(&disk.image());
        expect(&index, &[("X:\\$not internal.txt", 1)]);
        let expected = Unreadable { path: "X:\\...\\orphan.txt".into(), reason: "its folder no longer exists".into(), record: Some(28) };
        assert_eq!(index.meta.unreadable, [expected]);
    }

    #[test]
    fn damaged_records_are_reported_and_do_not_affect_others() {
        let mut disk = Disk::new(Layout::default());
        let dir = disk.dir(ROOT, "d", 0);
        for i in 0..100 {
            disk.file(dir, &format!("{i:03}.txt"), i);
        }
        let mut image = disk.image();
        let mft = Mft::locate(&image).unwrap();
        let at = |number: usize| mft.boot.mft as usize + number * 1024;
        image[at(40) + 510] ^= 0xFF; // interrupted write
        image[at(50)..at(50) + 4].copy_from_slice(b"BAAD");
        image[at(60) + 0x48 + 4] = 0xFF; // impossible attribute length
        image[at(60) + 0x48 + 7] = 0xFF;
        let index = index(&image);
        assert_eq!(index.len() - 1, 98);
        let numbers: Vec<&str> = index.meta.unreadable.iter().map(|u| u.path.as_str()).collect();
        assert_eq!(numbers, ["X:\\ file record 40", "X:\\ file record 50", "X:\\ file record 60"]);
    }

    /// A few thousand files of every kind.
    fn busy_disk(layout: Layout) -> Vec<u8> {
        let mut random = Random::new(11);
        let mut disk = Disk::new(layout);
        let mut dirs = vec![ROOT];
        while disk.next < RECORDS - 2 {
            let parent = dirs[random.below(dirs.len())];
            if random.below(6) == 0 {
                let name = format!("{}{}", rustyseek_core::synth::folder_name(&mut random), disk.next);
                dirs.push(disk.dir(parent, &name, 0));
            } else {
                let name = format!("{}{}", disk.next, rustyseek_core::synth::file_name(&mut random));
                disk.file(parent, &name, random.number() >> 30);
            }
        }
        disk.image()
    }

    #[test]
    fn the_result_does_not_depend_on_layout_or_threads() {
        let reference = listing(&index(&busy_disk(Layout::default())));
        assert_eq!(reference.len() as u64, RECORDS - 2 - 24);
        for layout in [
            Layout { pieces: 9, ..Layout::default() },
            Layout { pieces: 20, list: true, ..Layout::default() },
            Layout { cluster_size: 512, pieces: 3, ..Layout::default() },
            Layout { record_size: 4096, ..Layout::default() },
        ] {
            let image = busy_disk(layout);
            for settings in [SETTINGS, Settings { workers: 1, chunk: 4096 }, Settings { workers: 16, chunk: 32 << 10 }] {
                let progress = Progress::default();
                let index = scan(|| Ok(&image), meta(), settings, &progress).unwrap();
                assert_eq!(listing(&index), reference, "{layout:?} {settings:?}");
                assert_eq!(progress.fraction(), Some(1.0));
                assert_eq!(progress.entries(), RECORDS - 2 - 24 + 1); // and $Extend
            }
        }
    }

    /// Part of a disk that cannot be read.
    struct BadSector<'a>(&'a Vec<u8>, Range<u64>);

    impl ReadAt for BadSector<'_> {
        fn read_exact_at(&self, offset: u64, buffer: &mut [u8]) -> io::Result<()> {
            if offset < self.1.end && self.1.start < offset + buffer.len() as u64 {
                return Err(io::Error::from_raw_os_error(23));
            }
            self.0.read_exact_at(offset, buffer)
        }
    }

    /// A disk on which Windows is writing: the first reads of some records find them half written.
    struct Busy<'a> {
        disk: BadSector<'a>,
        /// Where such records are, and how many more reads will find them that way.
        unfinished: Mutex<HashMap<u64, u32>>,
        reads: AtomicUsize,
    }

    impl ReadAt for Busy<'_> {
        fn read_exact_at(&self, offset: u64, buffer: &mut [u8]) -> io::Result<()> {
            self.reads.fetch_add(1, Relaxed);
            self.disk.read_exact_at(offset, buffer)?;
            let end = offset + buffer.len() as u64;
            for (at, left) in self.unfinished.lock().unwrap().iter_mut().filter(|(at, _)| (offset..end).contains(*at)) {
                if *left > 0 {
                    *left -= 1;
                    buffer[(at - offset) as usize + 510] ^= 0xFF;
                }
            }
            Ok(())
        }
    }

    #[test]
    fn records_that_are_just_being_written_are_read_again() {
        let image = busy_disk(Layout::default());
        let expected = listing(&index(&image));
        let mft = Mft::locate(&image).unwrap().boot.mft;
        let settings = Settings { workers: 2, chunk: 1 << 20 };
        let mut random = Random::new(3);
        for (many, bad) in [(1, false), (100, false), (600, false), (600, true)] {
            // In the second of four chunks, which can also have an unreadable sector.
            let place = |number: usize| mft + (1024 + number as u64) * 1024;
            let unfinished: HashMap<u64, u32> = (0..many).map(|_| (place(random.below(1000)), 1 + random.below(2) as u32)).collect();
            let sector = if bad { place(1004)..place(1008) } else { 0..0 };
            let busy = Busy { disk: BadSector(&image, sector), unfinished: Mutex::new(unfinished), reads: AtomicUsize::new(0) };
            let index = scan(|| Ok(&busy), meta(), settings, &Progress::default()).unwrap();
            let damaged: Vec<_> = index.meta.unreadable.iter().filter(|item| item.path.contains("file record")).collect();
            if bad {
                assert_eq!(damaged.len(), 4, "{damaged:?}");
            } else {
                assert_eq!((damaged.len(), listing(&index) == expected), (0, true), "{many}: {damaged:?}");
                // One block, however many records in it need another look.
                assert!(busy.reads.load(Relaxed) <= 12, "{} reads", busy.reads.load(Relaxed));
            }
        }
    }

    #[test]
    fn unreadable_sectors_cost_only_the_records_in_them() {
        let image = busy_disk(Layout::default());
        let at = Mft::locate(&image).unwrap().boot.mft + 2000 * 1024;
        let index = scan(|| Ok(BadSector(&image, at..at + 4096)), meta(), SETTINGS, &Progress::default()).unwrap();
        let bad: Vec<_> = index.meta.unreadable.iter().filter(|u| u.path.contains("file record")).collect();
        assert_eq!(bad.len(), 4, "{bad:?}");
        assert!(index.len() > 3_500);

        // A failing disk is not asked thousands of times, but what comes before and in other chunks
        // is found.
        let place = |number: u64| Mft::locate(&image).unwrap().boot.mft + (1024 + number) * 1024;
        let disk = BadSector(&image, place(100)..place(900));
        let busy = Busy { disk, unfinished: Mutex::default(), reads: AtomicUsize::new(0) };
        let index = scan(|| Ok(&busy), meta(), Settings { workers: 1, chunk: 1 << 20 }, &Progress::default()).unwrap();
        let bad = |item: &&Unreadable| item.path.contains("file record");
        assert_eq!(index.meta.unreadable.iter().filter(bad).count(), 1024 - 100);
        assert!(busy.reads.load(Relaxed) < 200, "{} reads", busy.reads.load(Relaxed));
    }

    #[test]
    fn random_damage_never_panics() {
        let good = busy_disk(Layout { pieces: 5, list: true, ..Layout::default() });
        let mft = Mft::locate(&good).unwrap();
        let start = mft.boot.mft as usize;
        let mut random = Random::new(5);
        let mut survived = 0;
        for round in 0..150 {
            let mut image = good.clone();
            let range = if round % 3 == 0 { 0..start + 24 * 1024 } else { 0..image.len() };
            for _ in 0..1 + random.below(400) {
                let at = range.start + random.below(range.len());
                image[at] = random.number() as u8;
            }
            match scan(|| Ok(&image), meta(), SETTINGS, &Progress::default()) {
                Ok(_) => survived += 1,
                // That is how a panic in one of the workers ends.
                Err(error) => assert!(!error.to_string().contains("unexpectedly"), "{error}"),
            }
        }
        assert!(survived > 50, "{survived}");
    }

    /// A drive that is pulled out, or dies, in the middle of the table. Every read after that fails.
    #[test]
    fn a_drive_that_goes_away_during_the_scan_is_not_a_finished_index() {
        struct Stick<'a>(&'a Vec<u8>, &'a AtomicUsize);
        impl ReadAt for Stick<'_> {
            fn read_exact_at(&self, offset: u64, buffer: &mut [u8]) -> io::Result<()> {
                if self.1.fetch_add(1, Relaxed) >= 20 {
                    return Err(io::Error::from_raw_os_error(1167)); // "The device is not connected."
                }
                self.0.read_exact_at(offset, buffer)
            }
        }
        let (image, reads) = (busy_disk(Layout::default()), AtomicUsize::new(0));
        let result = scan(|| Ok(Stick(&image, &reads)), meta(), SETTINGS, &Progress::default());
        if let Ok(index) = result {
            panic!(
                "a finished index with {} of {} files, after {} reads that could not succeed",
                index.len() - 1,
                RECORDS - 2 - 24,
                reads.load(Relaxed) - 20
            );
        }
    }

    /// Windows takes a drive away for a moment to see whether it can be removed. That is no reason to
    /// give up some of the files, as with a damaged place on a disk.
    #[test]
    fn a_drive_that_is_away_for_a_moment_does_not_lose_files() {
        struct Blinking<'a>(&'a Vec<u8>, &'a AtomicUsize, [Range<usize>; 2]);
        impl ReadAt for Blinking<'_> {
            fn read_exact_at(&self, offset: u64, buffer: &mut [u8]) -> io::Result<()> {
                let number = self.1.fetch_add(1, Relaxed);
                if self.2.iter().any(|away| away.contains(&number)) {
                    return Err(io::Error::from_raw_os_error(21)); // "The device is not ready."
                }
                self.0.read_exact_at(offset, buffer)
            }
        }
        let image = busy_disk(Layout::default());
        let all = listing(&index(&image));
        for (first, length) in (0..40).flat_map(|first| [1, 2, 100].map(|length| (first, length))) {
            // Making sure that the drive is still there takes two reads. It can come back just for them.
            let away = [first..first + 1, first + 3..first + 3 + length];
            let reads = AtomicUsize::new(0);
            if let Ok(index) = scan(|| Ok(Blinking(&image, &reads, away.clone())), meta(), SETTINGS, &Progress::default()) {
                let is_record = |item: &&Unreadable| item.path.contains("file record");
                assert_eq!(index.meta.unreadable.iter().filter(is_record).count(), 0, "{away:?}");
                assert!(listing(&index) == all, "{away:?}: files are missing");
            }
        }
    }

    /// A record that says it continues a file counts only if the file's list of parts names it. Others
    /// are left over: on a drive in use for a moment, on a damaged one until chkdsk deletes them.
    #[test]
    fn parts_that_a_file_does_not_list_do_not_belong_to_it() {
        let mut disk = Disk::new(Layout::default());
        let base = disk.put(|d, me| {
            let mut r = d.record(me.number, true, false, None);
            r.resident(STANDARD_INFORMATION, None, &standard_information(WHEN_FILETIME, 0, 0));
            let own = [STANDARD_INFORMATION, FILE_NAME, DATA].map(|kind| list_entry(kind, 0, me.number, 1));
            r.resident(ATTRIBUTE_LIST, None, &own.concat());
            r.resident(FILE_NAME, None, &file_name(ROOT, "real.txt", 1));
            r.resident(DATA, None, &[0; 7]);
            r
        });
        disk.put(|d, me| {
            let mut r = d.record(me.number, true, false, Some(base));
            r.resident(FILE_NAME, None, &file_name(ROOT, "ghost.txt", 1));
            r.non_resident(DATA, 0, 1_000_000, &[Run { start: Some(90), clusters: 245 }]);
            r
        });
        expect(&index(&disk.image()), &[("X:\\real.txt", 7)]);
    }

    /// The parts of a file reach the disk at different moments, so one that is listed can be missing.
    #[test]
    fn a_file_with_a_missing_part_is_reported() {
        let mut disk = Disk::new(Layout::default());
        let file = disk.put(|d, me| {
            let mut r = d.record(me.number, true, false, None);
            r.resident(STANDARD_INFORMATION, None, &standard_information(WHEN_FILETIME, 0, 0));
            let list =
                [list_entry(FILE_NAME, 0, me.number, 1), list_entry(FILE_NAME, 0, me.number + 1, 1), list_entry(DATA, 0, me.number + 1, 1)];
            r.resident(ATTRIBUTE_LIST, None, &list.concat());
            r.resident(FILE_NAME, None, &file_name(ROOT, "big.iso", 1));
            r
        });
        let index = index(&disk.image());
        let records: Vec<_> = index.meta.unreadable.iter().filter_map(|item| item.record).collect();
        assert_eq!(records, [file.number as u32], "the index has {:?} and no hint that this is not true", listing(&index));
    }

    /// A long list of parts is not in the record. The scan does not look for it, but it notices when
    /// nobody knows the size.
    #[test]
    fn a_size_that_is_missing_is_reported_even_if_the_list_is_elsewhere() {
        let mut disk = Disk::new(Layout::default());
        let mut split = |name: &str, folder: Reference, is_dir: bool| {
            disk.put(|d, me| {
                let mut r = d.record(me.number, true, is_dir, None);
                r.resident(STANDARD_INFORMATION, None, &standard_information(WHEN_FILETIME, 0, 0));
                r.non_resident(ATTRIBUTE_LIST, 0, 640, &[Run { start: Some(90), clusters: 1 }]);
                r.resident(FILE_NAME, None, &file_name(folder, name, 1));
                r
            })
        };
        let (missing, complete) = (split("missing.iso", ROOT, false), split("complete.iso", ROOT, false));
        // Neither folders nor the change journal have a size.
        split("folder", ROOT, true);
        split("$UsnJrnl", Reference { number: 11, sequence: 11 }, false);
        disk.put(|d, me| {
            let mut r = d.record(me.number, true, false, Some(complete));
            r.non_resident(DATA, 0, 1_000_000, &[Run { start: Some(90), clusters: 245 }]);
            r
        });
        let index = index(&disk.image());
        let records: Vec<_> = index.meta.unreadable.iter().filter_map(|item| item.record).collect();
        assert_eq!(records, [missing.number as u32]);
        assert_eq!(listing(&index), [("X:\\complete.iso".to_string(), 1_000_000), ("X:\\folder".into(), 0), ("X:\\missing.iso".into(), 0)]);
    }

    /// What a damaged or malicious file says about the place of its list of parts must not lead to
    /// reading more than such a list can hold.
    #[test]
    fn a_list_of_parts_is_never_read_beyond_its_largest_size() {
        #[derive(Default)]
        struct Counting(Vec<u8>, u64);
        impl Records for Counting {
            fn record(&mut self, _: u32) -> Result<Option<Vec<u8>>, Error> {
                Ok(Some(self.0.clone()))
            }
            fn clusters(&mut self, run: Run, most: usize) -> Result<Vec<u8>, Error> {
                // The largest clusters there are.
                let length = (run.clusters << 21).min((most as u64).next_multiple_of(2 << 20));
                self.1 += length;
                Ok(vec![0; length as usize])
            }
            fn folder_date(&mut self, _: Reference) -> Result<Option<u64>, Error> {
                Ok(None)
            }
            fn links(&mut self, _: Reference) -> Option<Links> {
                None
            }
        }
        let mut r = RecordWriter::new(1024, 40, 3, true, false, None);
        r.resident(STANDARD_INFORMATION, None, &standard_information(WHEN_FILETIME, 0x20, 300));
        r.non_resident(ATTRIBUTE_LIST, 0, 64, &[Run { start: Some(77), clusters: 512 }; 170]);
        r.resident(FILE_NAME, None, &file_name(ROOT, "a", 1));
        let mut records = Counting(r.finish(), 0);
        let _ = look_up(&mut records, 40);
        assert!(records.1 <= 2 << 20, "{} MB read to memory for a list of 64 bytes", records.1 >> 20);
    }

    /// The first record alone says how large the table is. Nothing has been read of it by then.
    #[test]
    fn the_size_that_a_table_claims_to_have_costs_no_memory() {
        use rustyseek_ntfs::image::boot_sector;
        // 16 KB of a volume that claims to have 50 million file records.
        let clusters = 12_500_000;
        let mut first = RecordWriter::new(1024, 0, 1, true, false, None);
        first.non_resident(DATA, 0, clusters * 4096, &[Run { start: Some(3), clusters }]);
        let mut image = boot_sector(512, 4096, 1024, 1 << 40, 3, 2);
        image.resize(3 * 4096, 0);
        image.extend(first.finish());
        image.resize(4 * 4096, 0);

        // Every worker opens the volume before it reads. That is a good moment to look.
        let (before, most) = (rustyseek_win::memory().private, AtomicUsize::new(0));
        let open = || {
            most.fetch_max(rustyseek_win::memory().private, Relaxed);
            Ok(&image)
        };
        let stop = std::sync::Arc::new(rustyseek_win::Event::new().unwrap());
        stop.set();
        let _ = scan(open, meta(), SETTINGS, &Progress::until(vec![stop]));
        let used = most.load(Relaxed).saturating_sub(before) >> 20;
        assert!(used < 500, "{used} MB for an image of {} KB, before the first read", image.len() >> 10);
    }

    /// No cluster belongs to two places of the table. If it did, a few records could stand for as many
    /// files as there is room for on the drive.
    #[test]
    fn a_table_that_repeats_itself_does_not_list_files_repeatedly() {
        let mut disk = Disk::new(Layout::default());
        let dir = disk.dir(ROOT, "d", 0);
        disk.file(dir, "one.txt", 1);
        let mut image = disk.image();
        let at = Mft::locate(&image).unwrap().boot.mft;
        let mut first = RecordWriter::new(1024, 0, 1, true, false, None);
        let whole = Run { start: Some(at / 4096), clusters: RECORDS / 4 };
        first.non_resident(DATA, 0, 3 * RECORDS * 1024, &[whole; 3]);
        image[at as usize..][..1024].copy_from_slice(&first.finish());
        // The volume is large enough for that.
        image[0x28..0x30].copy_from_slice(&(1u64 << 20).to_le_bytes());
        if let Ok(index) = scan(|| Ok(&image), meta(), SETTINGS, &Progress::default()) {
            expect(&index, &[("X:\\d", 0), ("X:\\d\\one.txt", 1)]);
        }
    }

    /// Each read from a failing disk can take seconds, and Windows may be waiting to eject it.
    #[test]
    fn a_scan_can_be_stopped_while_nothing_can_be_read() {
        struct Failing<'a>(&'a Vec<u8>, &'a AtomicUsize, &'a rustyseek_win::Event);
        impl ReadAt for Failing<'_> {
            fn read_exact_at(&self, offset: u64, buffer: &mut [u8]) -> io::Result<()> {
                if self.1.fetch_add(1, Relaxed) >= 2 {
                    self.2.set();
                    return Err(io::Error::from_raw_os_error(1117)); // "I/O device error"
                }
                self.0.read_exact_at(offset, buffer)
            }
        }
        let (image, reads) = (busy_disk(Layout::default()), AtomicUsize::new(0));
        let stop = std::sync::Arc::new(rustyseek_win::Event::new().unwrap());
        let _ = scan(|| Ok(Failing(&image, &reads, &stop)), meta(), Settings::for_drive(Some(true)), &Progress::until(vec![stop.clone()]));
        let after = reads.load(Relaxed) - 3;
        assert!(after < 100, "{after} more reads after the scan was told to stop");
    }

    /// The disk optimizer moves this table as it moves files, all but the first 16 records. Then the
    /// old place holds something else; on an SSD it reads as zeros.
    #[test]
    fn a_table_that_is_moved_during_the_scan_is_noticed() {
        struct Moving<'a>(&'a Vec<u8>, &'a Vec<u8>, &'a AtomicUsize);
        impl ReadAt for Moving<'_> {
            fn read_exact_at(&self, offset: u64, buffer: &mut [u8]) -> io::Result<()> {
                let image = if self.2.fetch_add(1, Relaxed) < 20 { self.0 } else { self.1 };
                image.read_exact_at(offset, buffer)
            }
        }
        let before = busy_disk(Layout::default());
        let mft = Mft::locate(&before).unwrap();
        let (from, to) = (mft.boot.mft as usize + 16 * 1024, (mft.boot.mft + mft.size) as usize);
        let new = before.len().next_multiple_of(4096);
        let mut after = before.clone();
        after.resize(new, 0);
        after.extend(&before[from..to]);
        after.resize(after.len() + 4096, 0);
        after[from..to].fill(0);
        let mut first = RecordWriter::new(1024, 0, 1, true, false, None);
        let (start, moved) = (Run { start: Some(mft.boot.mft / 4096), clusters: 4 }, (to - from) as u64 / 4096);
        first.non_resident(DATA, 0, mft.size, &[start, Run { start: Some(new as u64 / 4096), clusters: moved }]);
        after[mft.boot.mft as usize..][..1024].copy_from_slice(&first.finish());
        let sectors = after.len() as u64 / 512;
        after[0x28..0x30].copy_from_slice(&sectors.to_le_bytes());
        // Before and after, everything is there.
        let all = listing(&index(&before)).len();
        assert_eq!(listing(&index(&after)).len(), all);

        let reads = AtomicUsize::new(0);
        if let Ok(index) = scan(|| Ok(Moving(&before, &after, &reads)), meta(), SETTINGS, &Progress::default()) {
            let unreadable = index.meta.unreadable.iter().filter(|item| item.path.contains("file record")).count();
            assert_eq!(index.len() - 1, all, "files are missing, and {unreadable} records are reported as unreadable");
        }
    }
}
