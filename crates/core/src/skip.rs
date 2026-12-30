//! A coarse map of the name table that lets a search skip most of it.
//!
//! Entries are divided into blocks of 32. For sequences of two and three bytes, one bit per block
//! tells whether the sequence occurs in any name of that block. A name containing `report`
//! contains `rep`, `epo`, `por`, `ort` and the pairs in them, so only blocks that have them all
//! need reading.
//!
//! Sequences are hashed to 2048 rows; a collision only means reading a block in vain. 64 blocks
//! form a slab, whose bits for one row are a single machine word. New entries only affect the
//! last slab. Deleted entries leave their bits behind until the index is compacted, which costs
//! a little time but never hides anything. The map takes 8 bytes per entry.

use std::ops::Range;

use rayon::prelude::*;

use crate::index::{make_room, wake};
use crate::name::SEPARATOR;

const BLOCK: usize = 32;
/// Entries per slab.
pub const SLAB: usize = 64 * BLOCK;
const ROWS: usize = 2048;

#[derive(Clone, Default)]
pub struct SkipMap {
    /// One word per row and slab; the rows of a slab are adjacent.
    words: Vec<u64>,
}

fn row(sequence: &[u8]) -> usize {
    // Starting with 1 keeps pairs and triples apart.
    let code = sequence.iter().fold(1, |code: u32, byte| code << 8 | u32::from(*byte));
    (code.wrapping_mul(0x9E37_79B1) >> (32 - ROWS.trailing_zeros())) as usize
}

/// Notes in one slab that `bytes` occur in a block. They begin and end with a separator.
fn mark(slab: &mut [u64], block: usize, bytes: &[u8]) {
    debug_assert!(bytes[0] == SEPARATOR && bytes[bytes.len() - 1] == SEPARATOR);
    for sequence in bytes.windows(3) {
        slab[row(sequence)] |= 1 << block;
        slab[row(&sequence[..2])] |= 1 << block;
    }
    slab[row(&bytes[bytes.len() - 2..])] |= 1 << block;
}

/// The rows that a byte sequence needs. Empty for a single byte, which fits every block.
pub fn rows(sequence: &[u8]) -> Vec<usize> {
    let mut rows: Vec<usize> = sequence.windows(3).chain(sequence.windows(2)).map(row).collect();
    rows.sort_unstable();
    rows.dedup();
    rows
}

impl SkipMap {
    /// `names` and `starts` are the name table and its offsets. The separators around a name
    /// count as part of it, so that the beginning and end of names can be searched for.
    pub fn new(names: &[u8], starts: &[u32]) -> Self {
        let entries = starts.len() - 1;
        let mut words = vec![0u64; entries.div_ceil(SLAB) * ROWS];
        words.par_chunks_mut(ROWS).enumerate().for_each(|(slab, words)| {
            for block in 0..64 {
                let first = slab * SLAB + block * BLOCK;
                if first >= entries {
                    break;
                }
                let last = (first + BLOCK).min(entries);
                mark(words, block, &names[starts[first] as usize - 1..starts[last] as usize]);
            }
        });
        Self { words }
    }

    /// Adds an entry behind all others. `bytes` is its name with the separators around it.
    pub fn push(&mut self, entry: usize, bytes: &[u8]) {
        let slab = entry / SLAB * ROWS;
        if self.words.len() < slab + ROWS {
            make_room(&mut self.words, ROWS);
            self.words.resize(slab + ROWS, 0);
        }
        mark(&mut self.words[slab..slab + ROWS], entry % SLAB / BLOCK, bytes);
    }

    /// The entries of a slab whose blocks contain all `rows`, as ranges in ascending order.
    pub fn candidates(&self, slab: usize, rows: &[usize]) -> impl Iterator<Item = Range<usize>> + use<> {
        let words = &self.words[slab * ROWS..][..ROWS];
        let mut blocks = rows.iter().fold(u64::MAX, |blocks, row| blocks & words[*row]);
        std::iter::from_fn(move || {
            if blocks == 0 {
                return None;
            }
            let first = blocks.trailing_zeros();
            let count = (blocks >> first).trailing_ones();
            blocks = blocks.checked_shr(first + count).and_then(|rest| rest.checked_shl(first + count)).unwrap_or(0);
            let start = slab * SLAB + first as usize * BLOCK;
            Some(start..start + count as usize * BLOCK)
        })
    }

    /// Prepares for this many more entries.
    pub fn make_room(&mut self, entries: usize) {
        make_room(&mut self.words, entries.div_ceil(SLAB) * ROWS);
    }

    pub fn wake(&self) {
        wake(&self.words);
    }

    pub fn heap_bytes(&self) -> usize {
        self.words.capacity() * 8
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::synth::{self, Random};
    use memchr::memmem;

    #[test]
    fn no_block_is_skipped_wrongly() {
        let mut random = Random::new(8);
        let mut names = vec![SEPARATOR];
        let mut starts = vec![1];
        for i in 0..30_000 {
            // Empty and very short names must not confuse it either.
            if i % 100 > 1 {
                names.extend(synth::file_name(&mut random).to_lowercase().bytes().take(random.below(40)));
            }
            names.push(SEPARATOR);
            starts.push(names.len() as u32);
        }
        let map = SkipMap::new(&names, &starts);
        let slabs = (starts.len() - 1).div_ceil(SLAB);
        let whole = |entry: usize| &names[starts[entry] as usize - 1..starts[entry + 1] as usize];
        let mut found = 0;
        for _ in 0..500 {
            let source = whole(random.below(30_000));
            let from = random.below(source.len());
            let wanted = &source[from..(from + 1 + random.below(7)).min(source.len())];
            let rows = rows(wanted);
            let ranges: Vec<_> = (0..slabs).flat_map(|slab| map.candidates(slab, &rows)).collect();
            assert!(ranges.windows(2).all(|w| w[0].end <= w[1].start));
            let finder = memmem::Finder::new(wanted);
            for entry in (0..30_000).filter(|e| finder.find(whole(*e)).is_some()) {
                assert!(ranges.iter().any(|r| r.contains(&entry)), "{wanted:?} in entry {entry}");
                found += 1;
            }
        }
        assert!(found > 100_000, "{found}");
    }

    #[test]
    fn a_word_found_in_few_places_leaves_little_to_read() {
        // Files that lie together tend to have similar names.
        let mut names = vec![SEPARATOR];
        let mut starts = vec![1];
        for i in 0..40_000 {
            let subject = ["holiday", "invoice", "texture", "chapter"][i / 10_000];
            names.extend(format!("{subject} {i}.dat").bytes());
            names.push(SEPARATOR);
            starts.push(names.len() as u32);
        }
        let map = SkipMap::new(&names, &starts);
        let rows = rows(b"invoice");
        let read: usize = (0..40_000usize.div_ceil(SLAB)).flat_map(|slab| map.candidates(slab, &rows)).map(|r| r.len()).sum();
        assert!((10_000..10_500).contains(&read), "{read}");
    }

    #[test]
    fn whole_slabs_and_single_blocks() {
        let ranges = |map: &SkipMap, slab, rows: &[usize]| -> Vec<_> { map.candidates(slab, rows).map(|r| (r.start, r.end)).collect() };
        let map = SkipMap { words: vec![u64::MAX; ROWS] };
        assert_eq!(ranges(&map, 0, &[]), [(0, SLAB)]);
        assert_eq!(ranges(&map, 0, &[5]), [(0, SLAB)]);
        let mut words = vec![0; 2 * ROWS];
        words[ROWS + 5] = 1 << 63 | 0b110;
        let map = SkipMap { words };
        assert_eq!(ranges(&map, 0, &[5]), []);
        assert_eq!(ranges(&map, 1, &[5]), [(SLAB + BLOCK, SLAB + 3 * BLOCK), (2 * SLAB - BLOCK, 2 * SLAB)]);
    }
}
