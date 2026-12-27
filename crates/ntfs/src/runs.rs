//! Run lists: where on disk the clusters of a file are.
//!
//! Each run is a header byte, whose halves give the sizes of the two numbers that follow: the
//! run's length and the distance from the previous run's position, both in clusters.

use crate::Error;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Run {
    /// First cluster on disk. `None` for a hole in a sparse file.
    pub start: Option<u64>,
    pub clusters: u64,
}

pub fn decode(mut bytes: &[u8]) -> Result<Vec<Run>, Error> {
    const DAMAGED: Error = Error::Damaged("unreadable run list");
    let mut runs = Vec::new();
    let mut position = 0i64;
    loop {
        // A list ends with a zero byte or with the attribute that holds it.
        let Some((&header, rest)) = bytes.split_first().filter(|(header, _)| **header != 0) else {
            return Ok(runs);
        };
        let (length_size, distance_size) = ((header & 0x0F) as usize, (header >> 4) as usize);
        let (length, rest) = rest.split_at_checked(length_size).ok_or(DAMAGED)?;
        let (distance, rest) = rest.split_at_checked(distance_size).ok_or(DAMAGED)?;
        let clusters = signed(length).filter(|n| *n > 0).ok_or(DAMAGED)? as u64;
        let start = if distance.is_empty() {
            None
        } else {
            position = position.checked_add(signed(distance).ok_or(DAMAGED)?).filter(|p| *p >= 0).ok_or(DAMAGED)?;
            Some(position as u64)
        };
        runs.push(Run { start, clusters });
        bytes = rest;
    }
}

/// Reads a little-endian number of one to eight bytes, extending its sign.
fn signed(bytes: &[u8]) -> Option<i64> {
    if bytes.is_empty() || bytes.len() > 8 {
        return None;
    }
    let fill = if bytes[bytes.len() - 1] & 0x80 != 0 { 0xFF } else { 0 };
    let mut full = [fill; 8];
    full[..bytes.len()].copy_from_slice(bytes);
    Some(i64::from_le_bytes(full))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::image::encode_runs;

    #[test]
    fn a_known_list() {
        // 0x18 clusters at 0x5634, then 0x20 clusters 0x100 before that, then a hole of 8.
        let bytes = [0x21, 0x18, 0x34, 0x56, 0x21, 0x20, 0x00, 0xFF, 0x01, 0x08, 0x00];
        assert_eq!(
            decode(&bytes).unwrap(),
            [Run { start: Some(0x5634), clusters: 0x18 }, Run { start: Some(0x5534), clusters: 0x20 }, Run { start: None, clusters: 8 },]
        );
    }

    #[test]
    fn encoding_round_trips() {
        let runs: Vec<Run> = [(1, 1), (127, 128), (128, 127), (5, 40_000), (9_000_000_000, 300), (2, 1 << 33)]
            .map(|(start, clusters)| Run { start: Some(start), clusters })
            .to_vec();
        assert_eq!(decode(&encode_runs(&runs)).unwrap(), runs);
    }

    #[test]
    fn damaged_lists_are_rejected() {
        for bytes in [
            &[0x21u8, 0x18][..],                                           // ends inside a run
            &[0x11, 0x00, 0x01],                                           // no length
            &[0x11, 0x05, 0x80],                                           // before the start of the disk
            &[0x01, 0xFF],                                                 // negative length
            &[0x99, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1], // numbers too long
            &[0x10, 0x05],                                                 // length size of zero
        ] {
            assert!(decode(bytes).is_err(), "{bytes:x?}");
        }
        assert_eq!(decode(&[]).unwrap(), []);
    }
}
