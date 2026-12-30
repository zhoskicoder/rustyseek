//! The boot sector: where the MFT is and how large things are.

use crate::runs::Run;
use crate::{Error, ReadAt, u16_at, u64_at};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Boot {
    /// Bytes per cluster, the unit of allocation.
    pub cluster_size: u64,
    /// Bytes per file record.
    pub record_size: usize,
    /// Bytes in the volume.
    pub volume_size: u64,
    /// Byte offsets of the MFT and of the copy of its first records.
    pub mft: u64,
    pub mft_mirror: u64,
}

/// Large enough for any sector size, and a valid length for an unbuffered read.
pub const BOOT_SIZE: usize = 4096;

impl Boot {
    pub fn parse(sector: &[u8]) -> Result<Self, Error> {
        if sector.get(3..11) != Some(b"NTFS    ") {
            return Err(Error::NotNtfs);
        }
        let short = Error::Damaged("the boot sector is too short");
        let (Some(sector_size), Some(&per_cluster), Some(sectors), Some(mft), Some(mirror), Some(&record_code)) = (
            u16_at(sector, 0x0B).map(u64::from),
            sector.get(0x0D),
            u64_at(sector, 0x28),
            u64_at(sector, 0x30),
            u64_at(sector, 0x38),
            sector.get(0x40),
        ) else {
            return Err(short);
        };
        if !(512..=4096).contains(&sector_size) || !sector_size.is_power_of_two() {
            return Err(Error::Damaged("impossible sector size"));
        }
        // Up to 128 sectors are written as such; larger clusters as a negative power of two.
        let sectors_per_cluster = match per_cluster {
            1..=128 if per_cluster.is_power_of_two() => u64::from(per_cluster),
            0xF0..=0xFF => 1 << (256 - u32::from(per_cluster)),
            _ => return Err(Error::Damaged("impossible cluster size")),
        };
        let cluster_size = sector_size * sectors_per_cluster;
        let record_size = match record_code as i8 {
            clusters @ 1.. => clusters as u64 * cluster_size,
            power @ -16..=-9 => 1 << -power,
            _ => 0,
        };
        if !(512..=65_536).contains(&record_size) || !record_size.is_power_of_two() || record_size < sector_size {
            return Err(Error::Damaged("impossible file record size"));
        }
        let volume_size = sectors.checked_mul(sector_size).ok_or(Error::Damaged("impossible volume size"))?;
        let locate = |cluster: u64| {
            cluster
                .checked_mul(cluster_size)
                .filter(|at| *at > 0 && *at < volume_size)
                .ok_or(Error::Damaged("the MFT lies outside the volume"))
        };
        Ok(Self { cluster_size, record_size: record_size as usize, volume_size, mft: locate(mft)?, mft_mirror: locate(mirror)? })
    }

    /// Where a run is on the volume, in bytes: its beginning and its length.
    pub(crate) fn place(&self, run: Run) -> Result<(u64, u64), Error> {
        let start = run.start.ok_or(Error::Damaged("a hole where there should be data"))?.checked_mul(self.cluster_size);
        let length = run.clusters.checked_mul(self.cluster_size);
        start
            .zip(length)
            .filter(|(start, length)| start.checked_add(*length).is_some_and(|end| end <= self.volume_size))
            .ok_or(Error::Damaged("clusters outside the volume"))
    }

    /// Reads the beginning of a run: `most` bytes, or a few more because only whole clusters are read.
    pub fn read(&self, volume: &impl ReadAt, run: Run, most: usize) -> Result<Vec<u8>, Error> {
        let (start, length) = self.place(run)?;
        let mut bytes = vec![0; length.min((most as u64).next_multiple_of(self.cluster_size)) as usize];
        volume.read_exact_at(start, &mut bytes)?;
        Ok(bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::image::boot_sector;

    #[test]
    fn common_geometries() {
        let boot = Boot::parse(&boot_sector(512, 4096, 1024, 1 << 34, 786_432, 2)).unwrap();
        assert_eq!(boot, Boot { cluster_size: 4096, record_size: 1024, volume_size: 1 << 34, mft: 3 << 30, mft_mirror: 8192 });
    }

    #[test]
    fn large_clusters_and_records() {
        let boot = Boot::parse(&boot_sector(512, 2 << 20, 4096, 1 << 40, 3, 1)).unwrap();
        assert_eq!((boot.cluster_size, boot.record_size), (2 << 20, 4096));
        let boot = Boot::parse(&boot_sector(4096, 4096, 4096, 1 << 34, 4, 2)).unwrap();
        assert_eq!((boot.cluster_size, boot.record_size), (4096, 4096));
    }

    #[test]
    fn nonsense_is_rejected() {
        assert!(matches!(Boot::parse(&[0; 512]), Err(Error::NotNtfs)));
        assert!(matches!(Boot::parse(b""), Err(Error::NotNtfs)));
        let good = boot_sector(512, 4096, 1024, 1 << 30, 100, 2);
        for (at, value) in [(0x0B, 7), (0x0D, 0), (0x0D, 3), (0x0D, 200), (0x40, 0), (0x40, 0x80), (0x40, 3)] {
            let mut bad = good.clone();
            bad[at] = value;
            assert!(Boot::parse(&bad).is_err(), "byte {at} = {value}");
        }
        let mut outside = good.clone();
        outside[0x30..0x38].copy_from_slice(&u64::MAX.to_le_bytes());
        assert!(Boot::parse(&outside).is_err());
        assert!(Boot::parse(&good[..0x20]).is_err());
    }
}
