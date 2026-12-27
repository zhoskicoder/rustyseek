//! Writes NTFS images for tests and benchmarks: a boot sector and an MFT with whatever records
//! the caller supplies. File contents are not included.

use std::io::{self, Seek, SeekFrom, Write};

use crate::record::{ATTRIBUTE_LIST, DATA, FILE_NAME, Reference, STANDARD_INFORMATION};
use crate::runs::Run;

const SECTOR: u64 = 512;
pub const ROOT: Reference = Reference { number: 5, sequence: 5 };

/// How the MFT is laid out on the image.
#[derive(Clone, Copy, Debug)]
pub struct Layout {
    pub cluster_size: u64,
    pub record_size: usize,
    /// Number of separate pieces, placed on disk in reverse order.
    pub pieces: usize,
    /// Describe the pieces in further records through an attribute list.
    pub list: bool,
}

impl Default for Layout {
    fn default() -> Self {
        Self { cluster_size: 4096, record_size: 1024, pieces: 1, list: false }
    }
}

pub struct ImageWriter<W> {
    out: W,
    layout: Layout,
    records: u64,
    runs: Vec<Run>,
    position: u64,
}

impl<W: Write + Seek> ImageWriter<W> {
    /// Starts an image whose MFT has `records` records.
    pub fn new(out: W, records: u64, layout: Layout) -> io::Result<Self> {
        let clusters = (records * layout.record_size as u64).div_ceil(layout.cluster_size);
        let pieces = layout.pieces as u64;
        // Cluster 0 holds the boot sector and clusters from 1 the mirror. The rest is the MFT.
        let mut end = 1 + (4 * layout.record_size as u64).div_ceil(layout.cluster_size) + 1 + clusters + pieces;
        let mut runs = Vec::new();
        for piece in 0..pieces {
            let length = clusters * (piece + 1) / pieces - clusters * piece / pieces;
            end -= length + 1;
            runs.push(Run { start: Some(end), clusters: length });
        }
        let mut this = Self { out, layout, records, runs, position: u64::MAX };
        for number in 0..records.min(24) {
            this.put(number, &this.reserved_record(number))?;
        }
        Ok(this)
    }

    /// Writes one record. Numbers below 24 are written by [`new`](Self::new) but can be replaced.
    pub fn put(&mut self, number: u64, record: &[u8]) -> io::Result<()> {
        let mut at = number * self.layout.record_size as u64;
        let mut rest = record;
        for run in self.runs.clone() {
            let length = run.clusters * self.layout.cluster_size;
            if at >= length {
                at -= length;
                continue;
            }
            let (now, later) = rest.split_at(rest.len().min((length - at) as usize));
            self.write_at(run.start.unwrap_or(0) * self.layout.cluster_size + at, now)?;
            rest = later;
            at = 0;
            if rest.is_empty() {
                break;
            }
        }
        Ok(())
    }

    /// Writes the boot sector and the mirror, and returns the output.
    pub fn finish(mut self) -> io::Result<W> {
        let Layout { cluster_size, record_size, .. } = self.layout;
        let first = self.reserved_record(0);
        self.write_at(cluster_size, &first)?;
        let last = self.runs.iter().map(|r| r.start.unwrap_or(0) + r.clusters).max().unwrap_or(0);
        let size = (last + 1) * cluster_size;
        self.write_at(size - 1, &[0])?;
        let mft = self.runs[0].start.unwrap_or(0);
        let boot = boot_sector(SECTOR, cluster_size, record_size as u64, size, mft, 1);
        self.write_at(0, &boot)?;
        self.out.flush()?;
        Ok(self.out)
    }

    fn write_at(&mut self, at: u64, bytes: &[u8]) -> io::Result<()> {
        if self.position != at {
            self.out.seek(SeekFrom::Start(at))?;
        }
        self.out.write_all(bytes)?;
        self.position = at + bytes.len() as u64;
        Ok(())
    }

    /// The records Windows keeps for the file system itself.
    fn reserved_record(&self, number: u64) -> Vec<u8> {
        const NAMES: [&str; 12] =
            ["$MFT", "$MFTMirr", "$LogFile", "$Volume", "$AttrDef", ".", "$Bitmap", "$Boot", "$BadClus", "$Secure", "$UpCase", "$Extend"];
        let size = self.layout.record_size;
        let sequence = number.max(1) as u16;
        // With a list, records 16 to 23 describe the pieces after the first.
        let parts = self.runs.len().saturating_sub(1).div_ceil(8).max(1);
        if self.layout.list && (16..24).contains(&number) {
            let Some(part) = self.runs[1..].chunks(parts).nth(number as usize - 16) else {
                return RecordWriter::new(size, number as u32, sequence, false, false, None).finish();
            };
            let before = 1 + (number as usize - 16) * parts;
            let first_cluster = self.runs[..before].iter().map(|r| r.clusters).sum();
            let mut record = RecordWriter::new(size, number as u32, sequence, true, false, Some(Reference { number: 0, sequence: 1 }));
            record.non_resident(DATA, first_cluster, self.records * size as u64, part);
            return record.finish();
        }
        let Some(name) = NAMES.get(number as usize) else {
            return RecordWriter::new(size, number as u32, sequence, number < 16, false, None).finish();
        };
        let mut record = RecordWriter::new(size, number as u32, sequence, true, matches!(number, 5 | 11), None);
        record.resident(STANDARD_INFORMATION, None, &standard_information(0, 0x06, 0x100));
        if number == 0 && self.layout.list {
            let mut list = list_entry(STANDARD_INFORMATION, 0, 0, 1);
            let mut first_cluster = 0;
            list.extend(list_entry(DATA, 0, 0, 1));
            for i in 0..self.runs[1..].chunks(parts).len() {
                first_cluster += if i == 0 {
                    self.runs[0].clusters
                } else {
                    self.runs[1 + (i - 1) * parts..1 + i * parts].iter().map(|r| r.clusters).sum()
                };
                list.extend(list_entry(DATA, first_cluster, 16 + i as u64, 16 + i as u16));
            }
            record.resident(ATTRIBUTE_LIST, None, &list);
        }
        record.resident(FILE_NAME, None, &file_name(ROOT, name, 3));
        if number == 0 {
            let runs = if self.layout.list { &self.runs[..1] } else { &self.runs[..] };
            record.non_resident(DATA, 0, self.records * size as u64, runs);
        }
        record.finish()
    }
}

/// Builds one file record, attribute by attribute, in the order NTFS requires.
pub struct RecordWriter {
    bytes: Vec<u8>,
    size: usize,
}

const FIRST_ATTRIBUTE: usize = 0x48;

impl RecordWriter {
    pub fn new(size: usize, number: u32, sequence: u16, in_use: bool, is_dir: bool, base: Option<Reference>) -> Self {
        let mut bytes = vec![0; FIRST_ATTRIBUTE];
        bytes[..4].copy_from_slice(b"FILE");
        bytes[4..6].copy_from_slice(&0x30u16.to_le_bytes());
        bytes[6..8].copy_from_slice(&(size as u16 / 512 + 1).to_le_bytes());
        bytes[16..18].copy_from_slice(&sequence.to_le_bytes());
        bytes[20..22].copy_from_slice(&(FIRST_ATTRIBUTE as u16).to_le_bytes());
        bytes[22..24].copy_from_slice(&(in_use as u16 | (is_dir as u16) << 1).to_le_bytes());
        bytes[28..32].copy_from_slice(&(size as u32).to_le_bytes());
        bytes[32..40].copy_from_slice(&base.map_or(0, Reference::to_raw).to_le_bytes());
        bytes[44..48].copy_from_slice(&number.to_le_bytes());
        Self { bytes, size }
    }

    pub fn resident(&mut self, kind: u32, name: Option<&str>, value: &[u8]) {
        let name: Vec<u8> = name.unwrap_or("").encode_utf16().flat_map(u16::to_le_bytes).collect();
        let value_at = (24 + name.len()).next_multiple_of(8);
        let mut attribute = vec![0; (value_at + value.len()).next_multiple_of(8)];
        attribute[9] = (name.len() / 2) as u8;
        attribute[10..12].copy_from_slice(&24u16.to_le_bytes());
        attribute[16..20].copy_from_slice(&(value.len() as u32).to_le_bytes());
        attribute[20..22].copy_from_slice(&(value_at as u16).to_le_bytes());
        attribute[24..24 + name.len()].copy_from_slice(&name);
        attribute[value_at..value_at + value.len()].copy_from_slice(value);
        self.push(kind, attribute);
    }

    pub fn non_resident(&mut self, kind: u32, first_cluster: u64, size: u64, runs: &[Run]) {
        let encoded = encode_runs(runs);
        let clusters: u64 = runs.iter().map(|r| r.clusters).sum();
        let mut attribute = vec![0; (64 + encoded.len()).next_multiple_of(8)];
        attribute[8] = 1;
        attribute[16..24].copy_from_slice(&first_cluster.to_le_bytes());
        attribute[24..32].copy_from_slice(&(first_cluster + clusters).wrapping_sub(1).to_le_bytes());
        attribute[32..34].copy_from_slice(&64u16.to_le_bytes());
        if first_cluster == 0 {
            for at in [40, 48, 56] {
                attribute[at..at + 8].copy_from_slice(&size.to_le_bytes());
            }
        }
        attribute[64..64 + encoded.len()].copy_from_slice(&encoded);
        self.push(kind, attribute);
    }

    fn push(&mut self, kind: u32, mut attribute: Vec<u8>) {
        attribute[..4].copy_from_slice(&kind.to_le_bytes());
        let length = attribute.len() as u32;
        attribute[4..8].copy_from_slice(&length.to_le_bytes());
        self.bytes.extend(attribute);
    }

    /// Adds the end marker and the protection against interrupted writes.
    pub fn finish(mut self) -> Vec<u8> {
        self.bytes.extend([0xFF, 0xFF, 0xFF, 0xFF, 0, 0, 0, 0]);
        assert!(self.bytes.len() <= self.size, "the attributes do not fit into one record");
        let used = self.bytes.len() as u32;
        self.bytes[24..28].copy_from_slice(&used.to_le_bytes());
        self.bytes.resize(self.size, 0);
        let counter = 7u16.to_le_bytes();
        self.bytes[0x30..0x32].copy_from_slice(&counter);
        for block in 1..=self.size / 512 {
            let end = block * 512 - 2;
            self.bytes.copy_within(end..end + 2, 0x30 + block * 2);
            self.bytes[end..end + 2].copy_from_slice(&counter);
        }
        self.bytes
    }
}

pub fn standard_information(modified: u64, attributes: u32, security_id: u32) -> Vec<u8> {
    let mut value = vec![0; 72];
    value[8..16].copy_from_slice(&modified.to_le_bytes());
    value[32..36].copy_from_slice(&attributes.to_le_bytes());
    value[52..56].copy_from_slice(&security_id.to_le_bytes());
    value
}

pub fn file_name(parent: Reference, name: &str, namespace: u8) -> Vec<u8> {
    file_name_utf16(parent, &name.encode_utf16().collect::<Vec<_>>(), namespace)
}

pub fn file_name_utf16(parent: Reference, name: &[u16], namespace: u8) -> Vec<u8> {
    let mut value = vec![0; 66];
    value[..8].copy_from_slice(&parent.to_raw().to_le_bytes());
    value[64] = name.len() as u8;
    value[65] = namespace;
    value.extend(name.iter().flat_map(|u| u.to_le_bytes()));
    value
}

pub fn list_entry(kind: u32, first_cluster: u64, record: u64, sequence: u16) -> Vec<u8> {
    let mut entry = vec![0; 32];
    entry[..4].copy_from_slice(&kind.to_le_bytes());
    entry[4..6].copy_from_slice(&32u16.to_le_bytes());
    entry[7] = 26;
    entry[8..16].copy_from_slice(&first_cluster.to_le_bytes());
    entry[16..24].copy_from_slice(&Reference { number: record, sequence }.to_raw().to_le_bytes());
    entry
}

pub fn boot_sector(sector: u64, cluster: u64, record: u64, volume: u64, mft: u64, mirror: u64) -> Vec<u8> {
    let mut boot = vec![0; 512];
    boot[3..11].copy_from_slice(b"NTFS    ");
    boot[0x0B..0x0D].copy_from_slice(&(sector as u16).to_le_bytes());
    let per_cluster = cluster / sector;
    boot[0x0D] = if per_cluster <= 128 { per_cluster as u8 } else { (256 - u64::from(per_cluster.ilog2())) as u8 };
    let sectors = volume / sector;
    boot[0x28..0x30].copy_from_slice(&sectors.to_le_bytes());
    boot[0x30..0x38].copy_from_slice(&mft.to_le_bytes());
    boot[0x38..0x40].copy_from_slice(&mirror.to_le_bytes());
    boot[0x40] = if record >= cluster { (record / cluster) as u8 } else { (-(record.ilog2() as i8)) as u8 };
    boot
}

pub fn encode_runs(runs: &[Run]) -> Vec<u8> {
    fn shortest(value: i64) -> Vec<u8> {
        let bytes = value.to_le_bytes();
        let length = (1..8).find(|n| value >> (n * 8 - 1) == value >> 63).unwrap_or(8);
        bytes[..length].to_vec()
    }
    let mut out = Vec::new();
    let mut position = 0;
    for run in runs {
        let length = shortest(run.clusters as i64);
        let distance = run.start.map_or(Vec::new(), |start| shortest(start as i64 - position));
        position = run.start.map_or(position, |start| start as i64);
        out.push((distance.len() << 4 | length.len()) as u8);
        out.extend(length);
        out.extend(distance);
    }
    out.push(0);
    out
}
