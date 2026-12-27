//! A read-only parser for the parts of NTFS that list files: the boot sector and the master file
//! table (MFT).
//!
//! It runs with administrator rights on whatever disk is plugged in, so every length and offset
//! read from disk is checked, and the crate contains no unsafe code. Damaged input yields an
//! error for the affected record, never a panic.
#![forbid(unsafe_code)]

pub mod boot;
#[cfg(any(test, feature = "image-builder"))]
pub mod image;
pub mod journal;
pub mod mft;
pub mod record;
pub mod runs;

use std::io;

/// Positioned reads from a volume or an image of one. On a real volume, offsets and lengths must
/// be multiples of the sector size.
pub trait ReadAt {
    fn read_exact_at(&self, offset: u64, buffer: &mut [u8]) -> io::Result<()>;
}

impl ReadAt for Vec<u8> {
    fn read_exact_at(&self, offset: u64, buffer: &mut [u8]) -> io::Result<()> {
        let range = usize::try_from(offset).ok().and_then(|from| Some(from..from.checked_add(buffer.len())?));
        let source = range.and_then(|range| self.get(range)).ok_or(io::ErrorKind::UnexpectedEof)?;
        buffer.copy_from_slice(source);
        Ok(())
    }
}

impl<T: ReadAt + ?Sized> ReadAt for &T {
    fn read_exact_at(&self, offset: u64, buffer: &mut [u8]) -> io::Result<()> {
        (**self).read_exact_at(offset, buffer)
    }
}

#[cfg(windows)]
impl ReadAt for std::fs::File {
    fn read_exact_at(&self, mut offset: u64, mut buffer: &mut [u8]) -> io::Result<()> {
        use std::os::windows::fs::FileExt;
        while !buffer.is_empty() {
            match self.seek_read(buffer, offset) {
                Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
                Ok(read) => {
                    offset += read as u64;
                    buffer = &mut buffer[read..];
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) => return Err(error),
            }
        }
        Ok(())
    }
}

#[derive(Debug)]
pub enum Error {
    Io(io::Error),
    NotNtfs,
    Damaged(&'static str),
    Unsupported(&'static str),
}

impl From<io::Error> for Error {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(error) => write!(f, "{error}"),
            Self::NotNtfs => f.write_str("not an NTFS volume"),
            Self::Damaged(what) => write!(f, "damaged file system: {what}"),
            Self::Unsupported(what) => write!(f, "unsupported file system layout: {what}"),
        }
    }
}

impl std::error::Error for Error {}

// Little-endian fields. `None` means the field lies outside the data.

pub(crate) fn u16_at(bytes: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_le_bytes(*bytes.get(at..)?.first_chunk()?))
}

pub(crate) fn u32_at(bytes: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(*bytes.get(at..)?.first_chunk()?))
}

pub(crate) fn u64_at(bytes: &[u8], at: usize) -> Option<u64> {
    Some(u64::from_le_bytes(*bytes.get(at..)?.first_chunk()?))
}
