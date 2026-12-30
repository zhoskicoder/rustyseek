//! The change journal (USN journal), in which NTFS notes every change to a file or folder.
//!
//! Only *which* file changed matters here. What it is like now is better read from its record,
//! because a line of the journal describes the past.

use crate::record::Reference;
use crate::{Error, u16_at, u32_at, u64_at};

/// No line of the journal crosses from one page to the next, so reading can begin at any multiple
/// of this.
pub const PAGE: i64 = 4096;

pub mod reason {
    pub const DATA_OVERWRITE: u32 = 0x1;
    pub const DATA_EXTEND: u32 = 0x2;
    pub const DATA_TRUNCATION: u32 = 0x4;
    /// Writing to an alternate stream also changes the date of the file.
    pub const STREAM_OVERWRITE: u32 = 0x10;
    pub const STREAM_EXTEND: u32 = 0x20;
    pub const STREAM_TRUNCATION: u32 = 0x40;
    pub const FILE_CREATE: u32 = 0x100;
    pub const FILE_DELETE: u32 = 0x200;
    pub const SECURITY_CHANGE: u32 = 0x800;
    pub const RENAME_OLD_NAME: u32 = 0x1000;
    pub const RENAME_NEW_NAME: u32 = 0x2000;
    /// Dates or attributes.
    pub const BASIC_INFO_CHANGE: u32 = 0x8000;
    pub const HARD_LINK_CHANGE: u32 = 0x1_0000;
    pub const REPARSE_POINT_CHANGE: u32 = 0x10_0000;
    /// An alternate stream was added, removed or renamed.
    pub const STREAM_CHANGE: u32 = 0x20_0000;

    /// Changes to the list of names in a folder.
    pub const NAMES: u32 = FILE_CREATE | FILE_DELETE | RENAME_OLD_NAME | RENAME_NEW_NAME | HARD_LINK_CHANGE;
    /// Everything that can affect the index.
    pub const RELEVANT: u32 = NAMES
        | DATA_OVERWRITE
        | DATA_EXTEND
        | DATA_TRUNCATION
        | STREAM_OVERWRITE
        | STREAM_EXTEND
        | STREAM_TRUNCATION
        | STREAM_CHANGE
        | SECURITY_CHANGE
        | BASIC_INFO_CHANGE
        | REPARSE_POINT_CHANGE;
}

/// One line of the journal.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Change {
    pub file: Reference,
    /// The folder that contained the file when this happened.
    pub parent: Reference,
    /// Position in the journal.
    pub usn: i64,
    /// Windows file time.
    pub time: u64,
    /// Everything that has happened to the file since a program opened it; see [`reason`].
    pub reason: u32,
}

/// Splits what Windows returns for a journal read, after the leading position, into lines.
pub fn parse(mut lines: &[u8]) -> Result<Vec<Change>, Error> {
    const DAMAGED: Error = Error::Damaged("unreadable change journal");
    let mut changes = Vec::with_capacity(lines.len() / 80);
    while !lines.is_empty() {
        let length = u32_at(lines, 0).ok_or(DAMAGED)? as usize;
        let line = lines.get(..length).filter(|_| length >= 60).ok_or(DAMAGED)?;
        if u16_at(line, 4) != Some(2) {
            return Err(Error::Unsupported("change journal of another version"));
        }
        changes.push(Change {
            file: Reference::from_raw(u64_at(line, 8).ok_or(DAMAGED)?),
            parent: Reference::from_raw(u64_at(line, 16).ok_or(DAMAGED)?),
            usn: u64_at(line, 24).ok_or(DAMAGED)? as i64,
            time: u64_at(line, 32).ok_or(DAMAGED)?,
            reason: u32_at(line, 40).ok_or(DAMAGED)?,
        });
        lines = &lines[length..];
    }
    Ok(changes)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn line(change: &Change, name: &str) -> Vec<u8> {
        let name: Vec<u8> = name.encode_utf16().flat_map(u16::to_le_bytes).collect();
        let mut line = vec![0; (60 + name.len()).next_multiple_of(8)];
        let length = line.len() as u32;
        line[..4].copy_from_slice(&length.to_le_bytes());
        line[4] = 2;
        line[8..16].copy_from_slice(&change.file.to_raw().to_le_bytes());
        line[16..24].copy_from_slice(&change.parent.to_raw().to_le_bytes());
        line[24..32].copy_from_slice(&change.usn.to_le_bytes());
        line[32..40].copy_from_slice(&change.time.to_le_bytes());
        line[40..44].copy_from_slice(&change.reason.to_le_bytes());
        line[56..58].copy_from_slice(&(name.len() as u16).to_le_bytes());
        line[58] = 60;
        line[60..60 + name.len()].copy_from_slice(&name);
        line
    }

    fn sample() -> (Vec<Change>, Vec<u8>) {
        let changes: Vec<Change> = (1..40)
            .map(|i| Change {
                file: Reference { number: 100 + i, sequence: i as u16 },
                parent: Reference { number: 5, sequence: 5 },
                usn: 4096 + 80 * i as i64,
                time: 133_000_000_000_000_000 + i,
                reason: reason::FILE_CREATE,
            })
            .collect();
        // Without administrator rights Windows leaves the names empty.
        let names = ["", "a", "отчёт.pdf"];
        let bytes = changes.iter().enumerate().flat_map(|(i, change)| line(change, names[i % 3])).collect();
        (changes, bytes)
    }

    #[test]
    fn lines_of_different_lengths() {
        let (changes, bytes) = sample();
        assert_eq!(parse(&bytes).unwrap(), changes);
        assert!(parse(&[]).unwrap().is_empty());
    }

    #[test]
    fn other_versions_and_damage_are_noticed() {
        let (_, good) = sample();
        let mut bad = good.clone();
        bad[4] = 3;
        assert!(matches!(parse(&bad), Err(Error::Unsupported(_))));
        assert!(parse(&good[..good.len() - 1]).is_err());
        let mut endless = good.clone();
        endless[..4].fill(0);
        assert!(parse(&endless).is_err());
        let mut state = 1u64;
        for _ in 0..50_000 {
            state = state.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
            let mut bytes = good.clone();
            let at = (state >> 33) as usize % bytes.len();
            bytes[at] = (state >> 20) as u8;
            let _ = parse(&bytes);
        }
    }
}
