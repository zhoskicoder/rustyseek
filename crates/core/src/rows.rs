//! Finds rows by something other than their number, while an index is being updated.
//!
//! An open-addressing hash table that holds nothing but row numbers: 4 bytes each, a quarter to a
//! third of the places free. The keys stay in the index, so the caller works out hashes and
//! compares keys. Several rows may have the same key.

use crate::index::EntryId;

const FREE: EntryId = EntryId::MAX;

#[derive(Clone)]
pub(crate) struct RowMap {
    places: Vec<EntryId>,
    used: usize,
}

impl RowMap {
    /// An empty map with room for `rows` rows and some more.
    pub fn with_room(rows: usize) -> Self {
        let rows = rows + rows / 16 + 1024;
        Self { places: vec![FREE; rows + rows / 3 + 1], used: 0 }
    }

    /// Whether the next [`insert`](Self::insert) needs a larger map.
    pub fn is_full(&self) -> bool {
        self.used >= self.places.len() / 4 * 3
    }

    /// Where the search for a hash begins. Uses the upper bits, so any table size will do.
    fn home(&self, hash: u32) -> usize {
        ((u64::from(hash) * self.places.len() as u64) >> 32) as usize
    }

    fn after(&self, place: usize) -> usize {
        if place + 1 == self.places.len() { 0 } else { place + 1 }
    }

    /// Every row whose key can have this hash, and some that do not.
    pub fn candidates(&self, hash: u32) -> impl Iterator<Item = EntryId> + '_ {
        let mut place = self.home(hash);
        std::iter::from_fn(move || {
            let row = self.places[place];
            place = self.after(place);
            (row != FREE).then_some(row)
        })
    }

    pub fn insert(&mut self, hash: u32, row: EntryId) {
        debug_assert!(!self.is_full());
        let mut place = self.home(hash);
        while self.places[place] != FREE {
            place = self.after(place);
        }
        self.places[place] = row;
        self.used += 1;
    }

    /// Removes a row. `hash_of` gives the hash of any other row, because rows that had to make way
    /// for this one move closer to where their search begins.
    pub fn remove(&mut self, hash: u32, row: EntryId, hash_of: impl Fn(EntryId) -> u32) {
        let mut gap = self.home(hash);
        while self.places[gap] != row {
            if self.places[gap] == FREE {
                debug_assert!(false, "row {row} is not in the map");
                return;
            }
            gap = self.after(gap);
        }
        let size = self.places.len();
        let distance = |from: usize, to: usize| if to >= from { to - from } else { to + size - from };
        let mut place = self.after(gap);
        while self.places[place] != FREE {
            let home = self.home(hash_of(self.places[place]));
            if distance(home, place) >= distance(gap, place) {
                self.places[gap] = self.places[place];
                gap = place;
            }
            place = self.after(place);
        }
        self.places[gap] = FREE;
        self.used -= 1;
    }

    pub fn heap_bytes(&self) -> usize {
        self.places.capacity() * size_of::<EntryId>()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::synth::Random;
    use std::collections::HashMap;

    #[test]
    fn behaves_like_a_plain_map() {
        let mut random = Random::new(4);
        // Few distinct hashes, close together and at the end of the table, make long chains that
        // wrap around.
        for hashes in [30, 3_000, 1 << 20] {
            let hash = |key: u32| u32::MAX - (key % hashes) * 1_000;
            let mut map = RowMap { places: vec![FREE; 700], used: 0 };
            let mut plain: HashMap<EntryId, u32> = HashMap::new();
            for row in 0..20_000 {
                if map.is_full() || (!plain.is_empty() && random.below(2) == 0) {
                    let victim = *plain.keys().nth(random.below(plain.len())).unwrap();
                    map.remove(hash(plain[&victim]), victim, |other| hash(plain[&other]));
                    plain.remove(&victim);
                }
                let key = random.number() as u32;
                map.insert(hash(key), row);
                plain.insert(row, key);
                if row % 500 == 0 {
                    for (row, key) in &plain {
                        assert_eq!(map.candidates(hash(*key)).filter(|found| found == row).count(), 1);
                    }
                    assert_eq!(map.used, plain.len());
                }
            }
        }
    }
}
