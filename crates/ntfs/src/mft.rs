//! Locating the MFT on disk. It is itself a file, described by its own first record, and on an
//! old volume it can be in many pieces.

use crate::boot::{BOOT_SIZE, Boot};
use crate::record::{ATTRIBUTE_LIST, Attribute, DATA, Record, parse_attribute_list};
use crate::{Error, ReadAt};

/// A contiguous piece of the MFT.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Piece {
    /// Position within the MFT, in bytes.
    at: u64,
    /// Position on the volume, in bytes.
    disk: u64,
    length: u64,
}

pub struct Mft {
    pub boot: Boot,
    pieces: Vec<Piece>,
    /// Bytes that contain records; the rest of the allocation has never been used.
    pub size: u64,
}

/// Attribute lists are at most 256 KB.
const MAX_LIST: u64 = 256 << 10;

impl Mft {
    pub fn locate(volume: &impl ReadAt) -> Result<Self, Error> {
        let mut sector = vec![0; BOOT_SIZE];
        volume.read_exact_at(0, &mut sector)?;
        let boot = Boot::parse(&sector)?;
        // The first records are kept twice; use the copy if the original is damaged.
        Self::from_first_record(volume, boot, boot.mft)
            .or_else(|first| Self::from_first_record(volume, boot, boot.mft_mirror).map_err(|_| first))
    }

    fn from_first_record(volume: &impl ReadAt, boot: Boot, at: u64) -> Result<Self, Error> {
        const MISSING: Error = Error::Damaged("the MFT does not describe itself");
        let mut raw = vec![0; boot.record_size];
        volume.read_exact_at(at, &mut raw)?;
        let record = Record::open(&mut raw)?.ok_or(MISSING)?;
        let mut mft = Self { boot, pieces: Vec::new(), size: 0 };
        let mut list = None;
        for attribute in record.attributes() {
            let attribute = attribute?;
            match attribute.kind {
                ATTRIBUTE_LIST => list = Some(attribute),
                DATA if !attribute.is_named() => mft.add(&attribute)?,
                _ => {}
            }
        }
        if let Some(list) = list {
            mft.add_remaining(volume, &list)?;
        }
        let covered = mft.pieces.last().map_or(0, |p| p.at + p.length);
        if mft.size == 0 || mft.size > covered {
            return Err(Error::Damaged("part of the MFT cannot be located"));
        }
        if mft.record_count() > u64::from(u32::MAX) {
            return Err(Error::Unsupported("more than four billion file records"));
        }
        Ok(mft)
    }

    /// Follows the attribute list to the records that describe further pieces.
    fn add_remaining(&mut self, volume: &impl ReadAt, list: &Attribute) -> Result<(), Error> {
        let contents = match list.extents() {
            None => list.value().ok_or(Error::Damaged("unreadable attribute list"))?.to_vec(),
            Some(extents) if extents.size <= MAX_LIST => {
                let mut contents = Vec::new();
                for run in extents.runs()? {
                    let start = run.start.ok_or(Error::Damaged("the MFT has a hole"))?;
                    let (disk, length) = self.on_disk(start, run.clusters)?;
                    if contents.len() as u64 + length > MAX_LIST + self.boot.cluster_size {
                        return Err(Error::Damaged("the attribute list is too long"));
                    }
                    let from = contents.len();
                    contents.resize(from + length as usize, 0);
                    volume.read_exact_at(disk, &mut contents[from..])?;
                }
                contents.truncate(extents.size as usize);
                contents
            }
            Some(_) => return Err(Error::Damaged("the attribute list is too long")),
        };
        let mut parts: Vec<_> =
            parse_attribute_list(&contents)?.into_iter().filter(|e| e.kind == DATA && !e.named && e.record.number != 0).collect();
        parts.sort_by_key(|e| e.first_cluster);
        for part in parts {
            // Each of these records lies in a piece that is already known.
            let mut raw = vec![0; self.boot.record_size];
            let at = part.record.number.checked_mul(self.boot.record_size as u64).ok_or(Error::Damaged("impossible record number"))?;
            self.read(volume, at, &mut raw)?;
            let record = Record::open(&mut raw)?.ok_or(Error::Damaged("part of the MFT cannot be located"))?;
            for attribute in record.attributes() {
                let attribute = attribute?;
                if attribute.kind == DATA && !attribute.is_named() {
                    self.add(&attribute)?;
                }
            }
        }
        Ok(())
    }

    /// Appends the pieces described by one part of the MFT's data attribute.
    fn add(&mut self, attribute: &Attribute) -> Result<(), Error> {
        let extents = attribute.extents().ok_or(Error::Damaged("the MFT does not describe itself"))?;
        let mut at = self.pieces.last().map_or(0, |p| p.at + p.length);
        if extents.first_cluster.checked_mul(self.boot.cluster_size) != Some(at) {
            return Err(Error::Damaged("part of the MFT cannot be located"));
        }
        if at == 0 {
            self.size = extents.initialized.min(extents.size) / self.boot.record_size as u64 * self.boot.record_size as u64;
        }
        for run in extents.runs()? {
            let (disk, length) = self.on_disk(run.start.ok_or(Error::Damaged("the MFT has a hole"))?, run.clusters)?;
            self.pieces.push(Piece { at, disk, length });
            at = at
                .checked_add(length)
                .filter(|end| *end <= self.boot.volume_size)
                .ok_or(Error::Damaged("the MFT is larger than the volume"))?;
        }
        Ok(())
    }

    fn on_disk(&self, cluster: u64, clusters: u64) -> Result<(u64, u64), Error> {
        let start = cluster.checked_mul(self.boot.cluster_size);
        let length = clusters.checked_mul(self.boot.cluster_size);
        start
            .zip(length)
            .filter(|(start, length)| start.checked_add(*length).is_some_and(|end| end <= self.boot.volume_size))
            .ok_or(Error::Damaged("the MFT lies outside the volume"))
    }

    pub fn record_count(&self) -> u64 {
        self.size / self.boot.record_size as u64
    }

    pub fn piece_count(&self) -> usize {
        self.pieces.len()
    }

    /// Reads part of the MFT, wherever its pieces are.
    pub fn read(&self, volume: &impl ReadAt, mut at: u64, mut buffer: &mut [u8]) -> Result<(), Error> {
        while !buffer.is_empty() {
            let next = self.pieces.partition_point(|p| p.at <= at);
            let piece =
                self.pieces[..next].last().filter(|p| at < p.at + p.length).ok_or(Error::Damaged("a record lies outside the MFT"))?;
            let within = at - piece.at;
            let length = (piece.length - within).min(buffer.len() as u64) as usize;
            let (now, later) = buffer.split_at_mut(length);
            volume.read_exact_at(piece.disk + within, now)?;
            at += length as u64;
            buffer = later;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::image::{ImageWriter, Layout, RecordWriter};
    use std::io::Cursor;

    fn image(layout: Layout, records: u64) -> Vec<u8> {
        let mut writer = ImageWriter::new(Cursor::new(Vec::new()), records, layout).unwrap();
        for number in 24..records {
            let mut record = RecordWriter::new(layout.record_size, number as u32, 1, true, false, None);
            record.resident(DATA, None, &number.to_le_bytes());
            writer.put(number, &record.finish()).unwrap();
        }
        writer.finish().unwrap().into_inner()
    }

    fn check(volume: &Vec<u8>, records: u64, pieces: usize) {
        let mft = Mft::locate(volume).unwrap();
        assert_eq!((mft.record_count(), mft.piece_count()), (records, pieces));
        let size = mft.boot.record_size;
        let mut all = vec![0; mft.size as usize];
        mft.read(volume, 0, &mut all).unwrap();
        for number in 24..records {
            let raw = &mut all[number as usize * size..][..size];
            let record = Record::open(raw).unwrap().unwrap();
            assert_eq!(record.attributes().next().unwrap().unwrap().value().unwrap(), number.to_le_bytes());
        }
    }

    #[test]
    fn contiguous_and_fragmented_tables() {
        for (cluster_size, record_size) in [(4096, 1024), (512, 1024), (65_536, 1024), (4096, 4096)] {
            for pieces in [1, 2, 7] {
                let layout = Layout { cluster_size, record_size, pieces, list: false };
                check(&image(layout, 1024), 1024, pieces);
            }
        }
    }

    #[test]
    fn pieces_described_by_other_records() {
        for pieces in [3, 40] {
            let layout = Layout { pieces, list: true, ..Layout::default() };
            check(&image(layout, 2048), 2048, pieces);
        }
    }

    #[test]
    fn the_mirror_replaces_a_damaged_first_record() {
        let mut volume = image(Layout::default(), 256);
        let at = Boot::parse(&volume).unwrap().mft as usize;
        volume[at..at + 4].copy_from_slice(b"BAAD");
        check(&volume, 256, 1);
    }

    #[test]
    fn reads_outside_the_table_fail() {
        let volume = image(Layout::default(), 256);
        let mft = Mft::locate(&volume).unwrap();
        assert!(mft.read(&volume, mft.size + (1 << 30), &mut [0; 1024]).is_err());
        assert!(Mft::locate(&volume[..2000].to_vec()).is_err());
    }
}
