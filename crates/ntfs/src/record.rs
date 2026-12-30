//! File records and the attributes inside them.

use crate::runs::{self, Run};
use crate::{Error, u16_at, u32_at, u64_at};

pub const STANDARD_INFORMATION: u32 = 0x10;
pub const ATTRIBUTE_LIST: u32 = 0x20;
pub const FILE_NAME: u32 = 0x30;
pub const DATA: u32 = 0x80;
const END: u32 = 0xFFFF_FFFF;

/// Name of the short 8.3 alias that Windows generates for old programs.
pub const DOS_NAMESPACE: u8 = 2;

/// Attribute lists are never longer than this.
const MAX_LIST: usize = 256 << 10;

/// Records are protected in blocks of this size, whatever the sector size.
const BLOCK: usize = 512;

/// Points at a file record. The sequence number tells whether the record still describes the
/// same file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Reference {
    pub number: u64,
    pub sequence: u16,
}

impl Reference {
    pub fn from_raw(raw: u64) -> Self {
        Self { number: raw & 0xFFFF_FFFF_FFFF, sequence: (raw >> 48) as u16 }
    }

    pub fn to_raw(self) -> u64 {
        self.number | u64::from(self.sequence) << 48
    }
}

#[derive(Clone, Copy, Debug)]
pub struct Record<'a> {
    bytes: &'a [u8],
    attributes: usize,
    pub sequence: u16,
    pub is_dir: bool,
    /// Set when this record only continues another one that ran out of space.
    pub base: Option<Reference>,
}

impl<'a> Record<'a> {
    /// Checks and unprotects a raw record in place. Returns `None` for records not in use.
    ///
    /// NTFS replaces the last two bytes of every block with a counter so that an interrupted
    /// write can be recognised; the real bytes are kept in the record's header.
    pub fn open(bytes: &'a mut [u8]) -> Result<Option<Self>, Error> {
        Self::parse(bytes, false)
    }

    /// Opens a record that was not read from the disk but handed over by Windows, which keeps
    /// records in memory without that protection. A protected one is accepted as well.
    pub fn open_live(bytes: &'a mut [u8]) -> Result<Option<Self>, Error> {
        Self::parse(bytes, true)
    }

    fn parse(bytes: &'a mut [u8], is_live: bool) -> Result<Option<Self>, Error> {
        const HEADER: Error = Error::Damaged("unreadable record header");
        match bytes.first_chunk() {
            Some(b"FILE") => {}
            // Space reserved for future records.
            Some([0, 0, 0, 0]) => return Ok(None),
            _ => return Err(Error::Damaged("not a file record")),
        }
        let flags = u16_at(bytes, 22).ok_or(HEADER)?;
        if flags & 1 == 0 {
            return Ok(None);
        }
        let array = u16_at(bytes, 4).ok_or(HEADER)? as usize;
        let count = u16_at(bytes, 6).ok_or(HEADER)? as usize;
        if count < 2 || (count - 1) * BLOCK != bytes.len() || array + count * 2 > BLOCK - 2 {
            return Err(HEADER);
        }
        let counter = [bytes[array], bytes[array + 1]];
        let ends = |block: usize| block * BLOCK - 2..block * BLOCK;
        if (1..count).all(|block| bytes[ends(block)] == counter) {
            (1..count).for_each(|block| bytes.copy_within(array + block * 2..array + block * 2 + 2, ends(block).start));
        } else if !is_live {
            return Err(Error::Damaged("interrupted write"));
        }
        let attributes = u16_at(bytes, 20).ok_or(HEADER)? as usize;
        let used = u32_at(bytes, 24).ok_or(HEADER)? as usize;
        let base = Reference::from_raw(u64_at(bytes, 32).ok_or(HEADER)?);
        if used > bytes.len() || attributes > used {
            return Err(HEADER);
        }
        Ok(Some(Self {
            sequence: u16_at(bytes, 16).ok_or(HEADER)?,
            is_dir: flags & 2 != 0,
            base: (base.to_raw() != 0).then_some(base),
            attributes,
            bytes: &bytes[..used],
        }))
    }

    /// The record's attributes in order. Stops after the first damaged one.
    pub fn attributes(&self) -> impl Iterator<Item = Result<Attribute<'a>, Error>> + use<'a> {
        let bytes = self.bytes;
        let mut at = Some(self.attributes);
        std::iter::from_fn(move || {
            let start = at.take()?;
            let kind = u32_at(bytes, start);
            if kind == Some(END) {
                return None;
            }
            let attribute = (|| {
                let length = u32_at(bytes, start + 4)? as usize;
                let whole = bytes.get(start..start.checked_add(length)?).filter(|_| length >= 24)?;
                Some(Attribute { kind: kind?, bytes: whole })
            })();
            match attribute {
                Some(attribute) => {
                    at = Some(start + attribute.bytes.len());
                    Some(Ok(attribute))
                }
                None => Some(Err(Error::Damaged("unreadable attribute"))),
            }
        })
    }
}

#[derive(Clone, Copy, Debug)]
pub struct Attribute<'a> {
    pub kind: u32,
    bytes: &'a [u8],
}

impl<'a> Attribute<'a> {
    /// Named data attributes are alternate streams, not the file's contents.
    pub fn is_named(&self) -> bool {
        self.bytes[9] != 0
    }

    /// The value, if it is stored inside the record.
    pub fn value(&self) -> Option<&'a [u8]> {
        if self.bytes[8] != 0 {
            return None;
        }
        let length = u32_at(self.bytes, 16)? as usize;
        let start = u16_at(self.bytes, 20)? as usize;
        self.bytes.get(start..start.checked_add(length)?)
    }

    /// The description of a value stored in clusters of its own.
    pub fn extents(&self) -> Option<Extents<'a>> {
        if self.bytes[8] == 0 {
            return None;
        }
        Some(Extents {
            first_cluster: u64_at(self.bytes, 16)?,
            size: u64_at(self.bytes, 48)?,
            initialized: u64_at(self.bytes, 56)?,
            runs: self.bytes.get(u16_at(self.bytes, 32)? as usize..)?,
        })
    }

    /// The lines of an attribute list. A long one is not in its record but elsewhere on the disk. `read`
    /// gets the beginning of a run from there: the bytes asked for, or a few more. Whatever a damaged
    /// record claims, that is never more than such a list can have.
    pub fn list(&self, mut read: impl FnMut(Run, usize) -> Result<Vec<u8>, Error>) -> Result<Vec<ListEntry>, Error> {
        const DAMAGED: Error = Error::Damaged("unreadable attribute list");
        let Some(extents) = self.extents() else { return parse_attribute_list(self.value().ok_or(DAMAGED)?) };
        if extents.size > MAX_LIST as u64 {
            return Err(Error::Damaged("the attribute list is too long"));
        }
        let size = extents.size as usize;
        let mut contents = Vec::new();
        for run in extents.runs()? {
            if contents.len() >= size {
                break;
            }
            contents.extend(read(run, size - contents.len())?);
        }
        parse_attribute_list(contents.get(..size).ok_or(DAMAGED)?)
    }

    /// The length of the value. An attribute can be split over several records, and only the
    /// first part states the length; the others return `None`.
    pub fn size(&self) -> Option<u64> {
        match self.extents() {
            Some(extents) => (extents.first_cluster == 0).then_some(extents.size),
            None => self.value().map(|v| v.len() as u64),
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct Extents<'a> {
    /// Position of this part within the value, in clusters.
    pub first_cluster: u64,
    pub size: u64,
    /// Bytes that have ever been written; the rest reads as zeros.
    pub initialized: u64,
    runs: &'a [u8],
}

impl Extents<'_> {
    pub fn runs(&self) -> Result<Vec<Run>, Error> {
        runs::decode(self.runs)
    }
}

/// The parts of `$STANDARD_INFORMATION` that the index uses.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct StandardInformation {
    /// Last change to the contents, as a Windows file time.
    pub modified: u64,
    pub attributes: u32,
    pub security_id: u32,
}

impl StandardInformation {
    pub fn parse(value: &[u8]) -> Result<Self, Error> {
        const DAMAGED: Error = Error::Damaged("unreadable file times");
        Ok(Self {
            modified: u64_at(value, 8).ok_or(DAMAGED)?,
            attributes: u32_at(value, 32).ok_or(DAMAGED)?,
            // Volumes formatted by Windows NT 4 lack this field.
            security_id: u32_at(value, 52).unwrap_or(0),
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FileName<'a> {
    pub parent: Reference,
    pub namespace: u8,
    /// UTF-16, little-endian.
    pub name: &'a [u8],
}

impl<'a> FileName<'a> {
    pub fn parse(value: &'a [u8]) -> Result<Self, Error> {
        const DAMAGED: Error = Error::Damaged("unreadable file name");
        let length = *value.get(64).ok_or(DAMAGED)? as usize * 2;
        Ok(Self {
            parent: Reference::from_raw(u64_at(value, 0).ok_or(DAMAGED)?),
            namespace: *value.get(65).ok_or(DAMAGED)?,
            name: value.get(66..66 + length).filter(|name| !name.is_empty()).ok_or(DAMAGED)?,
        })
    }
}

/// One line of an attribute list: which record holds which part of which attribute.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ListEntry {
    pub kind: u32,
    pub named: bool,
    pub first_cluster: u64,
    pub record: Reference,
}

pub fn parse_attribute_list(mut list: &[u8]) -> Result<Vec<ListEntry>, Error> {
    const DAMAGED: Error = Error::Damaged("unreadable attribute list");
    let mut entries = Vec::new();
    while !list.is_empty() {
        let length = u16_at(list, 4).ok_or(DAMAGED)? as usize;
        let entry = list.get(..length).filter(|_| length >= 26).ok_or(DAMAGED)?;
        entries.push(ListEntry {
            kind: u32_at(entry, 0).ok_or(DAMAGED)?,
            named: entry[6] != 0,
            first_cluster: u64_at(entry, 8).ok_or(DAMAGED)?,
            record: Reference::from_raw(u64_at(entry, 16).ok_or(DAMAGED)?),
        });
        list = &list[length..];
    }
    Ok(entries)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::image::{RecordWriter, file_name, list_entry, standard_information};

    fn sample() -> Vec<u8> {
        let mut writer = RecordWriter::new(1024, 40, 3, true, false, None);
        writer.resident(STANDARD_INFORMATION, None, &standard_information(1234, 0x26, 300));
        writer.resident(FILE_NAME, None, &file_name(Reference { number: 5, sequence: 5 }, "Отчёт.pdf", 1));
        writer.resident(DATA, None, b"hello");
        writer.resident(DATA, Some("Zone.Identifier"), b"[ZoneTransfer]");
        writer.finish()
    }

    #[test]
    fn a_long_list_is_read_from_the_disk_but_never_too_much() {
        const CLUSTER: usize = 2 << 20;
        let list: Vec<u8> = (0..9_000).flat_map(|number| list_entry(FILE_NAME, 0, number, 1)).collect();
        let read = |size: usize, runs: &[Run]| {
            let mut writer = RecordWriter::new(1024, 40, 3, true, false, None);
            writer.non_resident(ATTRIBUTE_LIST, 0, size as u64, runs);
            let mut raw = writer.finish();
            let record = Record::open(&mut raw).unwrap().unwrap();
            let attribute = record.attributes().next().unwrap().unwrap();
            let mut total = 0;
            let result = attribute.list(|run, most| {
                assert!(most <= MAX_LIST);
                total += CLUSTER;
                // Cluster 7 has the list, all others have nothing in them.
                let mut bytes = vec![0; CLUSTER];
                bytes[..list.len()].copy_from_slice(&if run.start == Some(7) { list.clone() } else { vec![0; list.len()] });
                Ok(bytes)
            });
            assert!(total <= CLUSTER, "{total}");
            result
        };
        let run = |start: Option<u64>, clusters| Run { start, clusters };
        let all = read(32 * 5_000, &[run(Some(7), 1)]).unwrap();
        assert_eq!((all.len(), all[4_999].record.number), (5_000, 4_999));
        // Neither the length of a run nor the number of them makes a difference.
        assert_eq!(read(64, &[run(Some(7), 1 << 40)]).unwrap().len(), 2);
        assert_eq!(read(64, &[run(Some(7), 512); 100]).unwrap().len(), 2);
        assert!(read(64, &[]).is_err());
        assert!(read(64, &[run(Some(8), 1)]).is_err());
        assert!(read(MAX_LIST + 1, &[run(Some(7), 1)]).is_err());
    }

    #[test]
    fn a_complete_record() {
        let mut raw = sample();
        let record = Record::open(&mut raw).unwrap().unwrap();
        assert_eq!((record.sequence, record.is_dir, record.base), (3, false, None));
        let all: Vec<Attribute> = record.attributes().map(Result::unwrap).collect();
        assert_eq!(
            all.iter().map(|a| (a.kind, a.is_named())).collect::<Vec<_>>(),
            [(STANDARD_INFORMATION, false), (FILE_NAME, false), (DATA, false), (DATA, true)]
        );
        let info = StandardInformation::parse(all[0].value().unwrap()).unwrap();
        assert_eq!(info, StandardInformation { modified: 1234, attributes: 0x26, security_id: 300 });
        let name = FileName::parse(all[1].value().unwrap()).unwrap();
        assert_eq!(name.parent, Reference { number: 5, sequence: 5 });
        assert_eq!(name.name, "Отчёт.pdf".encode_utf16().flat_map(u16::to_le_bytes).collect::<Vec<_>>());
        assert_eq!(all[2].size(), Some(5));
    }

    #[test]
    fn protected_bytes_are_restored() {
        // Fill the record so that attribute data crosses the end of the first block.
        let contents: Vec<u8> = (0..700u32).map(|i| (i % 251) as u8).collect();
        let mut writer = RecordWriter::new(1024, 40, 1, true, false, None);
        writer.resident(DATA, None, &contents);
        let mut raw = writer.finish();
        let record = Record::open(&mut raw).unwrap().unwrap();
        assert_eq!(record.attributes().next().unwrap().unwrap().value().unwrap(), contents);
    }

    #[test]
    fn interrupted_writes_are_noticed() {
        let mut raw = sample();
        raw[1022] ^= 1;
        assert!(matches!(Record::open(&mut raw), Err(Error::Damaged("interrupted write"))));
    }

    #[test]
    fn records_handed_over_by_windows_need_no_repair() {
        let contents: Vec<u8> = (0..700u32).map(|i| (i % 251) as u8).collect();
        let mut writer = RecordWriter::new(1024, 40, 1, true, false, None);
        writer.resident(DATA, None, &contents);
        let mut raw = writer.finish();
        // The first time repairs it, the second time finds it repaired.
        for _ in 0..2 {
            let record = Record::open_live(&mut raw).unwrap().unwrap();
            assert_eq!(record.attributes().next().unwrap().unwrap().value().unwrap(), contents);
        }
        assert!(Record::open(&mut raw).is_err());
    }

    #[test]
    fn unused_records_are_skipped() {
        assert!(Record::open(&mut vec![0; 1024]).unwrap().is_none());
        let mut deleted = RecordWriter::new(1024, 40, 3, false, false, None).finish();
        assert!(Record::open(&mut deleted).unwrap().is_none());
        assert!(Record::open(&mut b"BAAD".repeat(256)).is_err());
        assert!(Record::open(&mut Vec::new()).is_err());
    }

    #[test]
    fn a_split_attribute_states_its_size_once() {
        let mut writer = RecordWriter::new(1024, 40, 3, true, false, None);
        let run = [Run { start: Some(100), clusters: 4 }];
        writer.non_resident(DATA, 0, 9_999, &run);
        writer.non_resident(DATA, 4, 9_999, &run);
        let mut raw = writer.finish();
        let record = Record::open(&mut raw).unwrap().unwrap();
        let sizes: Vec<_> = record.attributes().map(|a| a.unwrap().size()).collect();
        assert_eq!(sizes, [Some(9_999), None]);
        let first = record.attributes().next().unwrap().unwrap();
        assert_eq!(first.extents().unwrap().runs().unwrap(), run);
    }

    #[test]
    fn random_damage_never_panics() {
        let good = sample();
        let mut state = 1u64;
        let mut random = move || {
            state = state.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
            (state >> 33) as usize
        };
        let mut readable = 0;
        for _ in 0..200_000 {
            let mut raw = good.clone();
            for _ in 0..1 + random() % 4 {
                let at = random() % 420;
                raw[at] = random() as u8;
            }
            let Ok(Some(record)) = Record::open(&mut raw) else { continue };
            for attribute in record.attributes().take(100) {
                let Ok(attribute) = attribute else { break };
                readable += 1;
                let _ = (attribute.size(), attribute.is_named(), attribute.extents().map(|e| e.runs()));
                if let Some(value) = attribute.value() {
                    let _ = (FileName::parse(value), StandardInformation::parse(value), parse_attribute_list(value));
                }
            }
        }
        assert!(readable > 100_000);
    }
}
