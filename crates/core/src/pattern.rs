//! Names with placeholders, as in `*.pdf` or `img_????.jpg`: `*` stands for any text, or none, and
//! `?` for exactly one character. Neither can occur in a Windows file name.

use memchr::memchr2;

use crate::name::{SEPARATOR, first_len};

pub fn has_placeholders(text: &[u8]) -> bool {
    memchr2(b'*', b'?', text).is_some()
}

/// Whether a pattern fits a whole name. Both are in lower case.
pub fn fits(pattern: &[u8], name: &[u8]) -> bool {
    let (mut p, mut n) = (0, 0);
    // Where the pattern goes on after the last `*`, and which part of the name that was tried with.
    let mut retry = None;
    while n < name.len() {
        match pattern.get(p) {
            Some(b'*') => {
                p += 1;
                retry = Some((p, n));
            }
            Some(b'?') => {
                p += 1;
                n += first_len(&name[n..]);
            }
            Some(byte) if *byte == name[n] => {
                p += 1;
                n += 1;
            }
            _ => {
                // The `*` has to stand for one more character. Earlier ones need not change: if
                // they could stand for more, so can this one.
                let Some((after, from)) = retry else { return false };
                (p, n) = (after, from + first_len(&name[from..]));
                retry = Some((after, n));
            }
        }
    }
    pattern[p..].iter().all(|byte| *byte == b'*')
}

/// The longest text that every fitting name contains. It includes the separator before or after
/// the name if it has to be at the beginning or the end. Empty if there is no such text.
pub fn needle(pattern: &[u8]) -> Vec<u8> {
    let whole = [&[SEPARATOR], pattern, &[SEPARATOR]].concat();
    let longest = whole.split(|byte| matches!(byte, b'*' | b'?')).max_by_key(|piece| piece.len()).unwrap_or_default();
    if longest == [SEPARATOR] { Vec::new() } else { longest.to_vec() }
}

/// The definition of [`fits`], which can take very long.
#[cfg(test)]
pub(crate) fn reference(pattern: &[char], name: &[char]) -> bool {
    match (pattern.split_first(), name.split_first()) {
        (None, _) => name.is_empty(),
        (Some(('*', rest)), None) => reference(rest, name),
        (Some(('*', rest)), Some((_, shorter))) => reference(rest, name) || reference(pattern, shorter),
        (Some((wanted, rest)), Some((is, shorter))) => (*wanted == '?' || wanted == is) && reference(rest, shorter),
        (Some(_), None) => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::synth::Random;

    #[test]
    fn placeholders() {
        let fits = |pattern: &str, name: &str| fits(pattern.as_bytes(), name.as_bytes());
        assert!(fits("*.pdf", "report.pdf") && fits("*.pdf", ".pdf") && !fits("*.pdf", "report.pdf.txt"));
        assert!(fits("rep*2024*", "report 2024.docx") && !fits("rep*2024*", "my report 2024.docx"));
        assert!(fits("img_????.jpg", "img_0042.jpg") && !fits("img_????.jpg", "img_042.jpg"));
        assert!(fits("*", "") && fits("**", "x") && !fits("?", "") && !fits("?*", ""));
        assert!(fits("*ab", "aab") && fits("*aab*c", "aaaabxc") && !fits("*ab", "aba"));
        // One character, however many bytes it takes.
        assert!(fits("о??ёт", "отчёт") && fits("?", "🎉") && fits("*?🎉", "ж🎉") && !fits("??", "ж"));
    }

    #[test]
    fn needles() {
        let needle = |pattern: &str| String::from_utf8(needle(pattern.as_bytes())).unwrap();
        assert_eq!(needle("*.pdf"), ".pdf\0");
        assert_eq!(needle("rep*24"), "\0rep");
        assert_eq!(needle("*annual*"), "annual");
        assert_eq!(needle("*"), "");
        assert_eq!(needle("?"), "");
        assert_eq!(needle("a?"), "\0a");
    }

    #[test]
    fn agrees_with_the_definition() {
        let mut random = Random::new(17);
        let mut fitting = 0;
        for _ in 0..300_000 {
            let mut some = |letters: &[char], most: usize| {
                (0..random.below(most)).map(|_| letters[random.below(letters.len())]).collect::<Vec<char>>()
            };
            let (pattern, name) = (some(&['*', '?', 'a', 'b', 'ж'], 7), some(&['a', 'b', 'ж', '🎉'], 9));
            let (p, n): (String, String) = (pattern.iter().collect(), name.iter().collect());
            let expected = reference(&pattern, &name);
            assert_eq!(fits(p.as_bytes(), n.as_bytes()), expected, "{p} and {n}");
            fitting += u32::from(expected);
            if expected {
                let stored = [&[SEPARATOR], n.as_bytes(), &[SEPARATOR]].concat();
                assert!(memchr::memmem::find(&stored, &needle(p.as_bytes())).is_some(), "{p} and {n}");
            }
        }
        assert!(fitting > 10_000, "{fitting}");
    }
}
