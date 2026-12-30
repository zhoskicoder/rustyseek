//! Saving an index so that the next start is instant.
//!
//! A file holds a small header followed by the raw little-endian arrays of one volume, each with
//! a checksum. Loading reads every array straight into place. Only what cannot be computed again
//! quickly is stored.

use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::os::windows::fs::OpenOptionsExt;
use std::path::Path;
use std::time::{Duration, Instant};

use bytemuck::Pod;

use crate::index::{Journal, Sizes, Source, Table, Unreadable, VolumeIndex, VolumeMeta};

const MAGIC: &[u8; 8] = b"RUSTSEEK";
/// Increase whenever the layout changes; older files are then rebuilt instead of misread.
const VERSION: u32 = 4;
const MAX_HEADER: usize = 256 << 20;
const COLUMNS: usize = 10;

/// What Windows says about a file that another program is using.
const IN_USE: [i32; 2] = [32, 33];
/// It says this if that program keeps a file from being replaced, but also if that is forbidden.
const DENIED: i32 = 5;
/// How long to wait for such a program. Saving a large index takes about a second.
const PATIENCE: Duration = Duration::from_secs(if cfg!(test) { 60 } else { 10 });

#[derive(Debug)]
pub enum LoadError {
    Io(io::Error),
    NotAnIndex,
    OtherVersion(u32),
    Damaged(&'static str),
}

impl std::fmt::Display for LoadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(error) => write!(f, "cannot be read: {error}"),
            Self::NotAnIndex => f.write_str("is not a RustySeek index"),
            Self::OtherVersion(v) => write!(f, "was written by another version (format {v}, expected {VERSION})"),
            Self::Damaged(what) => write!(f, "is damaged: {what}"),
        }
    }
}

impl std::error::Error for LoadError {}

impl From<io::Error> for LoadError {
    fn from(error: io::Error) -> Self {
        match error.kind() {
            io::ErrorKind::UnexpectedEof => Self::Damaged("the file ends early"),
            _ => Self::Io(error),
        }
    }
}

/// Repeats something that fails because another program is using the file at the moment.
fn patiently<T>(errors: &[i32], action: impl Fn() -> io::Result<T>) -> io::Result<T> {
    let started = Instant::now();
    loop {
        match action() {
            Err(error) if error.raw_os_error().is_some_and(|code| errors.contains(&code)) && started.elapsed() < PATIENCE => {
                std::thread::sleep(Duration::from_millis(10));
            }
            result => return result,
        }
    }
}

/// Writes the index next to `path` and then moves it into place, so that the old file stays if the
/// program is interrupted. Returns the size in bytes.
///
/// This does not wait until the disk has everything, which can take many seconds while it is busy.
/// Should the power fail before that, the checksums tell, and the drive has to be scanned again.
///
/// Several programs can save the same drive. They take turns, and the last one wins.
pub fn save(index: &VolumeIndex, path: &Path) -> io::Result<u64> {
    let temporary = path.with_extension("tmp");
    // Others may read, rename or delete the file, but nobody else may write until it is in place.
    const SHARED: u32 = 1 | 4;
    let mut file = patiently(&IN_USE, || File::options().write(true).create(true).truncate(true).share_mode(SHARED).open(&temporary))?;
    let mut write = || -> io::Result<u64> {
        let t = &index.table;
        let columns: [&[u8]; COLUMNS] = [
            &t.names,
            bytemuck::cast_slice(&t.capitals),
            bytemuck::cast_slice(&t.name_start),
            bytemuck::cast_slice(&t.parent),
            bytemuck::cast_slice(&t.size.small),
            bytemuck::cast_slice(&t.modified),
            &t.flags,
            bytemuck::cast_slice(&t.record),
            bytemuck::cast_slice(&t.dir_entry),
            bytemuck::cast_slice(&t.dir_security),
        ];
        let mut header = Vec::new();
        write_meta(&mut header, &index.meta);
        header.extend((t.size.large.len() as u32).to_le_bytes());
        for (entry, size) in &t.size.large {
            header.extend(entry.to_le_bytes());
            header.extend(size.to_le_bytes());
        }
        for column in &columns {
            header.extend((column.len() as u64).to_le_bytes());
            header.extend(crc32fast::hash(column).to_le_bytes());
        }
        file.write_all(MAGIC)?;
        file.write_all(&VERSION.to_le_bytes())?;
        file.write_all(&(header.len() as u32).to_le_bytes())?;
        file.write_all(&crc32fast::hash(&header).to_le_bytes())?;
        file.write_all(&header)?;
        for column in &columns {
            file.write_all(column)?;
        }
        Ok(20 + header.len() as u64 + columns.iter().map(|c| c.len() as u64).sum::<u64>())
    };
    let written = write().and_then(|bytes| patiently(&[&IN_USE[..], &[DENIED]].concat(), || fs::rename(&temporary, path)).map(|()| bytes));
    if written.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    written
}

pub fn load(path: &Path) -> Result<VolumeIndex, LoadError> {
    let mut file = patiently(&IN_USE, || File::open(path))?;
    let file_size = file.metadata()?.len();
    let mut fixed = [0; 20];
    file.read_exact(&mut fixed).map_err(|_| LoadError::NotAnIndex)?;
    let word = |at: usize| u32::from_le_bytes([fixed[at], fixed[at + 1], fixed[at + 2], fixed[at + 3]]);
    if &fixed[..8] != MAGIC {
        return Err(LoadError::NotAnIndex);
    }
    if word(8) != VERSION {
        return Err(LoadError::OtherVersion(word(8)));
    }
    let header_len = word(12) as usize;
    if header_len > MAX_HEADER || header_len as u64 > file_size {
        return Err(LoadError::Damaged("the header is too long"));
    }
    let mut header = vec![0; header_len];
    file.read_exact(&mut header)?;
    if crc32fast::hash(&header) != word(16) {
        return Err(LoadError::Damaged("the header checksum does not match"));
    }
    let mut fields = Fields(&header);
    let meta = read_meta(&mut fields)?;
    let large = (0..fields.u32()?).map(|_| Ok((fields.u32()?, fields.u64()?))).collect::<Result<_, LoadError>>()?;
    let mut remaining = file_size - 20 - header_len as u64;
    let mut column = |fields: &mut Fields| -> Result<(usize, u32), LoadError> {
        let (len, checksum) = (fields.u64()?, fields.u32()?);
        remaining = remaining.checked_sub(len).ok_or(LoadError::Damaged("the file ends early"))?;
        Ok((len as usize, checksum))
    };
    let mut lengths = Vec::with_capacity(COLUMNS);
    for _ in 0..COLUMNS {
        lengths.push(column(&mut fields)?);
    }
    let table = Table {
        names: read_column(&mut file, lengths[0])?,
        capitals: read_column(&mut file, lengths[1])?,
        name_start: read_column(&mut file, lengths[2])?,
        parent: read_column(&mut file, lengths[3])?,
        size: Sizes { small: read_column(&mut file, lengths[4])?, large },
        modified: read_column(&mut file, lengths[5])?,
        flags: read_column(&mut file, lengths[6])?,
        record: read_column(&mut file, lengths[7])?,
        dir_entry: read_column(&mut file, lengths[8])?,
        dir_security: read_column(&mut file, lengths[9])?,
    };
    VolumeIndex::from_table(meta, table).map_err(LoadError::Damaged)
}

fn read_column<T: Pod>(file: &mut File, (bytes, checksum): (usize, u32)) -> Result<Vec<T>, LoadError> {
    if bytes % size_of::<T>() != 0 {
        return Err(LoadError::Damaged("a column has an odd length"));
    }
    let mut column = vec![T::zeroed(); bytes / size_of::<T>()];
    let raw: &mut [u8] = bytemuck::cast_slice_mut(&mut column);
    file.read_exact(raw)?;
    if crc32fast::hash(raw) != checksum {
        return Err(LoadError::Damaged("a checksum does not match"));
    }
    Ok(column)
}

fn write_meta(out: &mut Vec<u8>, meta: &VolumeMeta) {
    let text = |out: &mut Vec<u8>, text: &str| {
        out.extend((text.len() as u32).to_le_bytes());
        out.extend(text.as_bytes());
    };
    text(out, &meta.id);
    text(out, &meta.mount);
    text(out, &meta.label);
    text(out, &meta.file_system);
    out.extend(meta.serial.to_le_bytes());
    out.push(match meta.source {
        Source::Mft => 0,
        Source::Folders => 1,
    });
    out.extend(meta.scanned_at.to_le_bytes());
    out.extend(meta.current_at.to_le_bytes());
    out.push(meta.journal.is_some() as u8);
    let journal = meta.journal.unwrap_or(Journal { id: 0, next_usn: 0 });
    out.extend(journal.id.to_le_bytes());
    out.extend(journal.next_usn.to_le_bytes());
    out.extend((meta.unreadable.len() as u32).to_le_bytes());
    for item in &meta.unreadable {
        text(out, &item.path);
        text(out, &item.reason);
        out.extend(item.record.unwrap_or(u32::MAX).to_le_bytes());
    }
}

fn read_meta(fields: &mut Fields) -> Result<VolumeMeta, LoadError> {
    Ok(VolumeMeta {
        id: fields.text()?,
        mount: fields.text()?,
        label: fields.text()?,
        file_system: fields.text()?,
        serial: fields.u32()?,
        source: match fields.take(1)?[0] {
            0 => Source::Mft,
            _ => Source::Folders,
        },
        scanned_at: fields.u64()? as i64,
        current_at: fields.u64()? as i64,
        journal: {
            let present = fields.take(1)?[0] != 0;
            let journal = Journal { id: fields.u64()?, next_usn: fields.u64()? as i64 };
            present.then_some(journal)
        },
        unreadable: {
            let count = fields.u32()?;
            let mut all = Vec::new();
            for _ in 0..count {
                let (path, reason, record) = (fields.text()?, fields.text()?, fields.u32()?);
                all.push(Unreadable { path, reason, record: (record != u32::MAX).then_some(record) });
            }
            all
        },
    })
}

/// Reads the header front to back.
struct Fields<'a>(&'a [u8]);

impl<'a> Fields<'a> {
    fn take(&mut self, count: usize) -> Result<&'a [u8], LoadError> {
        let (head, rest) = self.0.split_at_checked(count).ok_or(LoadError::Damaged("the header ends early"))?;
        self.0 = rest;
        Ok(head)
    }

    fn u32(&mut self) -> Result<u32, LoadError> {
        Ok(u32::from_le_bytes(self.take(4)?.try_into().expect("four bytes were taken")))
    }

    fn u64(&mut self) -> Result<u64, LoadError> {
        Ok(u64::from_le_bytes(self.take(8)?.try_into().expect("eight bytes were taken")))
    }

    fn text(&mut self) -> Result<String, LoadError> {
        let length = self.u32()? as usize;
        String::from_utf8(self.take(length)?.to_vec()).map_err(|_| LoadError::Damaged("the header contains invalid text"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::index::flag;
    use crate::synth::{self, Random};

    struct Folder(std::path::PathBuf);

    impl Folder {
        fn new(name: &str) -> Self {
            let path = std::env::temp_dir().join(format!("rustyseek-test-{}-{name}", std::process::id()));
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for Folder {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn sample() -> VolumeIndex {
        let mut index = synth::volume(5_000, 42);
        index.meta.label = "Диск".into();
        index.meta.serial = 0xCAFE_1234;
        index.meta.journal = Some(Journal { id: 77, next_usn: 123_456 });
        index.meta.unreadable = vec![
            Unreadable { path: r"S:\x".into(), reason: "access denied".into(), record: None },
            Unreadable { path: r"S:\ file record 7".into(), reason: "damaged".into(), record: Some(7) },
        ];
        index
    }

    #[test]
    fn a_saved_index_loads_unchanged() {
        let folder = Folder::new("round-trip");
        let path = folder.0.join("s.rsk");
        let index = sample();
        let bytes = save(&index, &path).unwrap();
        assert_eq!(bytes, fs::metadata(&path).unwrap().len());
        let loaded = load(&path).unwrap();
        assert_eq!(loaded.meta, index.meta);
        assert_eq!(loaded.len(), index.len());
        assert_eq!((&loaded.table.names, &loaded.table.size, &loaded.places), (&index.table.names, &index.table.size, &index.places));
        for e in 0..index.len() as u32 {
            assert_eq!(loaded.path(e), index.path(e));
            assert_eq!((loaded.size(e), loaded.modified(e), loaded.flags(e)), (index.size(e), index.modified(e), index.flags(e)));
        }
        assert_eq!((&loaded.table.record, &loaded.table.dir_security), (&index.table.record, &index.table.dir_security));
        // Saving again replaces the file and leaves nothing else behind.
        save(&loaded, &path).unwrap();
        assert_eq!(fs::read_dir(&folder.0).unwrap().count(), 1);
    }

    #[test]
    fn every_damaged_byte_is_noticed() {
        let folder = Folder::new("damage");
        let path = folder.0.join("s.rsk");
        save(&synth::volume(300, 1), &path).unwrap();
        let good = fs::read(&path).unwrap();
        let mut random = Random::new(3);
        for _ in 0..400 {
            let mut bad = good.clone();
            let at = random.below(bad.len());
            bad[at] ^= 1 << random.below(8);
            fs::write(&path, &bad).unwrap();
            assert!(load(&path).is_err(), "byte {at}");
        }
        for _ in 0..100 {
            fs::write(&path, &good[..random.below(good.len())]).unwrap();
            assert!(load(&path).is_err());
        }
    }

    #[test]
    fn inconsistent_tables_are_rejected_even_with_valid_checksums() {
        let folder = Folder::new("inconsistent");
        let path = folder.0.join("s.rsk");
        let breakages: [fn(&mut VolumeIndex); 8] = [
            |i| i.table.parent[9] = u32::MAX,
            |i| i.table.name_start[9] = 0,
            |i| i.table.names[0] = b'x',
            |i| i.table.dir_entry[1] = 5_000_000,
            |i| i.table.size.small.truncate(3),
            |i| i.table.record.truncate(3),
            // Files in a folder that has been deleted.
            |i| i.table.flags[i.table.dir_entry[1] as usize] |= flag::GONE,
            |i| {
                // Two folders inside each other.
                let (a, b) = (i.table.dir_entry[1] as usize, i.table.dir_entry[2] as usize);
                i.table.parent[a] = 2;
                i.table.parent[b] = 1;
            },
        ];
        for (n, damage) in breakages.iter().enumerate() {
            let mut index = synth::volume(300, 1);
            damage(&mut index);
            save(&index, &path).unwrap();
            assert!(matches!(load(&path), Err(LoadError::Damaged(_))), "breakage {n}");
        }
    }

    #[test]
    fn other_files_are_recognised() {
        let folder = Folder::new("other");
        let path = folder.0.join("s.rsk");
        fs::write(&path, b"just some text that is long enough").unwrap();
        assert!(matches!(load(&path), Err(LoadError::NotAnIndex)));
        fs::write(&path, b"").unwrap();
        assert!(matches!(load(&path), Err(LoadError::NotAnIndex)));
        save(&synth::volume(10, 1), &path).unwrap();
        let mut bytes = fs::read(&path).unwrap();
        bytes[8] = 200;
        fs::write(&path, bytes).unwrap();
        assert!(matches!(load(&path), Err(LoadError::OtherVersion(200))));
    }

    /// `rsk watch` can be saving a drive while `rsk index` does the same and `rsk search` loads it.
    #[test]
    fn several_programs_can_use_one_file() {
        let folder = Folder::new("together");
        let path = folder.0.join("s.rsk");
        let indexes = [synth::volume(60_000, 1), synth::volume(50_000, 2), synth::volume(3_000, 3)];
        save(&indexes[0], &path).unwrap();
        let sizes: Vec<usize> = indexes.iter().map(VolumeIndex::len).collect();
        std::thread::scope(|scope| {
            for index in &indexes {
                scope.spawn(|| {
                    for round in 0..25 {
                        save(index, &path).unwrap_or_else(|error| panic!("round {round}: {error}"));
                    }
                });
            }
            for _ in 0..2 {
                scope.spawn(|| (0..60).for_each(|_| assert!(sizes.contains(&load(&path).unwrap().len()))));
            }
        });
        assert_eq!(fs::read_dir(&folder.0).unwrap().count(), 1);
    }
}
