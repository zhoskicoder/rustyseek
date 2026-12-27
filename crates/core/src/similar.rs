//! Typo-tolerant matching.
//!
//! Finds where a word occurs in a name with a few mistakes: a missing, extra or wrong character,
//! or two neighbours swapped. This is Myers' bit-parallel edit distance with Hyyrö's extension
//! for swaps; one machine word holds a whole column of the classic table.

use memchr::memmem;

use crate::name;

/// Longer words are cut here; one machine word holds one bit per character.
const MAX_CHARS: usize = 64;

pub struct Similar {
    len: u32,
    ascii: [u64; 128],
    other: Vec<(u32, u64)>,
    allowed: u32,
    pieces: Vec<Vec<u8>>,
}

impl Similar {
    /// Prepares a folded word. Words under four characters return `None`: with a mistake allowed
    /// they would match nearly everything.
    pub fn new(word: &[u8]) -> Option<Self> {
        let chars: Vec<u32> = name::code_points(word).take(MAX_CHARS).collect();
        let allowed = match chars.len() {
            0..4 => return None,
            4..8 => 1,
            _ => 2,
        };
        let mut this = Self { len: chars.len() as u32, ascii: [0; 128], other: Vec::new(), allowed, pieces: pieces(&chars) };
        for (i, &cp) in chars.iter().enumerate() {
            let bit = 1u64 << i;
            match this.ascii.get_mut(cp as usize) {
                Some(positions) => *positions |= bit,
                None => match this.other.iter_mut().find(|(c, _)| *c == cp) {
                    Some((_, positions)) => *positions |= bit,
                    None => this.other.push((cp, bit)),
                },
            }
        }
        Some(this)
    }

    /// Short byte sequences, at least one of which occurs unchanged in every name that
    /// [`errors`](Self::errors) accepts. Looking for these first rules out most names cheaply.
    pub fn pieces(&self) -> &[Vec<u8>] {
        &self.pieces
    }

    /// The fewest mistakes with which the word occurs anywhere in `folded_name`, if that is
    /// within the allowance.
    pub fn errors(&self, folded_name: &[u8]) -> Option<u32> {
        self.scan(folded_name, false)
    }

    /// Like [`errors`](Self::errors), but the word must begin exactly at the start of `rest`.
    pub fn errors_at_start(&self, rest: &[u8]) -> Option<u32> {
        self.scan(rest, true)
    }

    fn scan(&self, text: &[u8], anchored: bool) -> Option<u32> {
        let last = 1u64 << (self.len - 1);
        let mut vertical_plus = u64::MAX;
        let mut vertical_minus = 0u64;
        let mut previous_diagonal = 0u64;
        let mut previous_positions = 0u64;
        let mut score = self.len;
        let mut best = score;
        // An anchored match cannot extend further than the word plus its allowance.
        let limit = if anchored { (self.len + self.allowed) as usize } else { usize::MAX };
        for cp in name::code_points(text).take(limit) {
            let positions = self.positions(cp);
            let swapped = ((!previous_diagonal & positions) << 1) & previous_positions;
            let diagonal =
                (((positions & vertical_plus).wrapping_add(vertical_plus)) ^ vertical_plus) | positions | vertical_minus | swapped;
            let mut horizontal_plus = vertical_minus | !(diagonal | vertical_plus);
            let mut horizontal_minus = diagonal & vertical_plus;
            if horizontal_plus & last != 0 {
                score += 1;
            } else if horizontal_minus & last != 0 {
                score -= 1;
            }
            horizontal_plus = horizontal_plus << 1 | anchored as u64;
            horizontal_minus <<= 1;
            vertical_plus = horizontal_minus | !(diagonal | horizontal_plus);
            vertical_minus = horizontal_plus & diagonal;
            previous_diagonal = diagonal;
            previous_positions = positions;
            best = best.min(score);
            if best == 0 {
                break;
            }
        }
        (best <= self.allowed).then_some(best)
    }

    fn positions(&self, cp: u32) -> u64 {
        match self.ascii.get(cp as usize) {
            Some(positions) => *positions,
            None => self.other.iter().find(|(c, _)| *c == cp).map_or(0, |(_, positions)| *positions),
        }
    }
}

/// Cuts a word into one more piece than it may contain mistakes. A mistake damages one piece, so
/// one is left intact.
///
/// The exception is a swap of the two characters on either side of a cut, which damages both
/// pieces. For that case, the characters around each cut are added with the swap applied. With
/// two mistakes allowed, the middle piece has at least three characters, so that no single second
/// mistake can damage both the remaining piece and the swapped one.
fn pieces(chars: &[u32]) -> Vec<Vec<u8>> {
    let n = chars.len();
    let cuts = if n < 8 {
        vec![n / 2]
    } else {
        let first = n.div_ceil(3);
        vec![first, first + (n - first).div_ceil(2)]
    };
    let bounds = [&[0], &cuts[..], &[n]].concat();
    let mut all: Vec<Vec<u8>> = bounds.windows(2).map(|w| name::encode_all(&chars[w[0]..w[1]])).collect();
    for &cut in &cuts {
        let mut swapped = chars.to_vec();
        swapped.swap(cut - 1, cut);
        // If only one mistake is allowed, the rest of the word is intact and all of it can be used.
        let around = if cuts.len() == 1 { 0..n } else { cut - 2..cut + 2 };
        all.push(name::encode_all(&swapped[around]));
    }
    // A piece that contains another one adds nothing.
    all.sort_by_key(Vec::len);
    let mut kept: Vec<Vec<u8>> = Vec::new();
    for piece in all {
        if !kept.iter().any(|k| memmem::find(&piece, k).is_some()) {
            kept.push(piece);
        }
    }
    kept
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::synth::Random;

    fn has_a_piece(word: &Similar, name: &str) -> bool {
        word.pieces().iter().any(|p| memmem::find(name.as_bytes(), p).is_some())
    }

    /// The textbook table, for comparison. `anchored` fixes where the match begins.
    fn reference(word: &[char], text: &[char], anchored: bool) -> u32 {
        let (m, n) = (word.len(), text.len());
        let mut table = vec![vec![0u32; n + 1]; m + 1];
        for (i, row) in table.iter_mut().enumerate() {
            row[0] = i as u32;
        }
        if anchored {
            table[0] = (0..=n as u32).collect();
        }
        for i in 1..=m {
            for j in 1..=n {
                let cost = (word[i - 1] != text[j - 1]) as u32;
                let mut best = (table[i - 1][j] + 1).min(table[i][j - 1] + 1).min(table[i - 1][j - 1] + cost);
                if i > 1 && j > 1 && word[i - 1] == text[j - 2] && word[i - 2] == text[j - 1] {
                    best = best.min(table[i - 2][j - 2] + 1);
                }
                table[i][j] = best;
            }
        }
        *table[m].iter().min().unwrap()
    }

    #[test]
    fn finds_common_typos() {
        for (typed, name, errors) in [
            ("documnet", "my documents", 1),
            ("reprot", "annual_report.xlsx", 1),
            ("recipt", "receipt.pdf", 1),
            ("budgget", "budget 2024.xlsx", 1),
            ("отчот", "отчёт.docx", 1),
            ("фотграфии", "фотографии с моря", 1),
            ("screensoht", "screenshot (4).png", 1),
            ("prezentaton", "presentation.pptx", 2),
        ] {
            let word = Similar::new(typed.as_bytes()).unwrap();
            assert_eq!(word.errors(name.as_bytes()), Some(errors), "{typed} in {name}");
            assert!(has_a_piece(&word, name), "{typed} in {name}");
        }
    }

    #[test]
    fn rejects_unrelated_names_and_short_words() {
        assert_eq!(Similar::new("invoice".as_bytes()).unwrap().errors(b"holiday.jpg"), None);
        assert!(Similar::new("abc".as_bytes()).is_none());
        assert!(Similar::new("мир".as_bytes()).is_none());
    }

    /// Also checks that the pieces never miss a name that would have been accepted.
    #[test]
    fn agrees_with_the_textbook_algorithm() {
        let mut random = Random::new(7);
        let alphabet: Vec<char> = "abcdefghijжя1".chars().collect();
        let (mut accepted, mut double_mistakes) = (0, 0);
        for round in 0..300_000 {
            let word: Vec<char> = (0..4 + random.below(9)).map(|_| alphabet[random.below(alphabet.len())]).collect();
            let text: Vec<char> = if round % 8 == 0 {
                (0..random.below(20)).map(|_| alphabet[random.below(alphabet.len())]).collect()
            } else {
                // Damage a copy of the word so that near misses are common.
                let mut copy = word.clone();
                for _ in 0..1 + random.below(3) {
                    let at = random.below(copy.len());
                    match random.below(6) {
                        0 if copy.len() > 1 => {
                            copy.remove(at);
                        }
                        1 => copy.insert(at, alphabet[random.below(alphabet.len())]),
                        2 => copy[at] = alphabet[random.below(alphabet.len())],
                        _ if at > 0 => copy.swap(at - 1, at),
                        _ => {}
                    }
                }
                copy
            };
            let (w, t): (String, String) = (word.iter().collect(), text.iter().collect());
            let similar = Similar::new(w.as_bytes()).unwrap();
            for anchored in [false, true] {
                let expected = Some(reference(&word, &text, anchored)).filter(|e| *e <= similar.allowed);
                let got = if anchored { similar.errors_at_start(t.as_bytes()) } else { similar.errors(t.as_bytes()) };
                assert_eq!(got, expected, "{w} in {t}, anchored: {anchored}");
                if let Some(errors) = expected {
                    accepted += 1;
                    double_mistakes += (errors == 2) as u32;
                    assert!(has_a_piece(&similar, &t), "{w} in {t}");
                }
            }
        }
        assert!(accepted > 200_000 && double_mistakes > 50_000, "{accepted} accepted, {double_mistakes} with two mistakes");
    }
}
