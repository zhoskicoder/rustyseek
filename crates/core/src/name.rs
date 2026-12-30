//! File names as bytes.
//!
//! Windows names are UTF-16 and may contain unpaired surrogates, which UTF-8 cannot express.
//! Names are kept as WTF-8: ordinary UTF-8, except that a lone surrogate is written as the three
//! bytes its code point would take. Every name survives the round trip back to UTF-16, so every
//! file can be opened.

use std::borrow::Cow;

use rayon::prelude::*;

/// Ends each name in the name table. It cannot occur in a Windows file name.
pub const SEPARATOR: u8 = 0;

/// Appends a little-endian UTF-16 name, as NTFS stores it, to `out`.
pub fn push_utf16le(out: &mut Vec<u8>, name: &[u8]) {
    let start = out.len();
    let (units, _) = name.as_chunks::<2>();
    for pair in units {
        if pair[1] != 0 || pair[0] >= 0x80 || pair[0] == 0 {
            out.truncate(start);
            push_utf16(out, units.iter().map(|unit| u16::from_le_bytes(*unit)));
            return;
        }
        out.push(pair[0]);
    }
}

/// Appends a UTF-16 name to `out`. A null, which only a damaged disk can contain, becomes `?`.
pub fn push_utf16(out: &mut Vec<u8>, units: impl IntoIterator<Item = u16>) {
    for unit in char::decode_utf16(units) {
        match unit {
            Ok('\0') => out.push(b'?'),
            Ok(c) => push_code_point(out, c as u32),
            Err(lone) => push_code_point(out, lone.unpaired_surrogate() as u32),
        }
    }
}

/// Converts a stored name or path back to UTF-16 without loss.
pub fn to_utf16(name: &[u8]) -> Vec<u16> {
    let mut out = Vec::with_capacity(name.len());
    for cp in code_points(name) {
        if cp < 0x1_0000 {
            out.push(cp as u16);
        } else {
            let v = cp - 0x1_0000;
            out.push(0xD800 | (v >> 10) as u16);
            out.push(0xDC00 | (v & 0x3FF) as u16);
        }
    }
    out
}

/// Text for the screen. Lone surrogates become the replacement character.
pub fn display(name: &[u8]) -> Cow<'_, str> {
    match std::str::from_utf8(name) {
        Ok(text) => Cow::Borrowed(text),
        Err(_) => code_points(name).map(|cp| char::from_u32(cp).unwrap_or(char::REPLACEMENT_CHARACTER)).collect::<String>().into(),
    }
}

/// Lower-cases names in place and returns where the capitals were: one bit per byte, set at the
/// first byte of every letter that changed. [`restore`] reverses this exactly.
///
/// The length never changes. A few letters are left alone because their lower-case form has a
/// different length or could not be undone, such as the Kelvin sign; they only match themselves.
pub fn fold(bytes: &mut [u8]) -> Vec<u64> {
    /// Blocks of 64 bytes per unit of parallel work.
    const PART: usize = 1 << 10;
    let mut capitals = vec![0u64; bytes.len().div_ceil(64)];
    if bytes.len() <= 64 * PART {
        // Handing a single name to other threads would take far longer than doing it here.
        fold_ascii(bytes, &mut capitals);
    } else {
        bytes.par_chunks_mut(64 * PART).zip(capitals.par_chunks_mut(PART)).for_each(|(bytes, capitals)| fold_ascii(bytes, capitals));
    }
    let mut at = 0;
    while let Some(next) = next_non_ascii(bytes, at) {
        let (cp, len) = decode(&bytes[next..]);
        let folded = fold_code_point(cp);
        if folded != cp {
            encode(folded, &mut bytes[next..next + len]);
            capitals[next / 64] |= 1 << (next % 64);
        }
        at = next + len;
    }
    capitals
}

fn fold_ascii(bytes: &mut [u8], capitals: &mut [u64]) {
    for (block, bits) in bytes.chunks_mut(64).zip(capitals) {
        for (i, byte) in block.iter_mut().enumerate() {
            let capital = byte.is_ascii_uppercase();
            *bits |= u64::from(capital) << i;
            *byte |= u8::from(capital) << 5;
        }
    }
}

/// Appends the original spelling of a folded name to `out`. `is_capital` looks up the bit for a
/// position in the name.
pub fn restore(out: &mut Vec<u8>, folded: &[u8], is_capital: impl Fn(usize) -> bool) {
    let mut at = 0;
    while at < folded.len() {
        if folded[at].is_ascii() {
            out.push(folded[at] ^ u8::from(is_capital(at)) << 5);
            at += 1;
            continue;
        }
        let (cp, len) = decode(&folded[at..]);
        match char::from_u32(cp).filter(|_| is_capital(at)).and_then(single_upper) {
            Some(capital) => push_code_point(out, capital),
            None => out.extend_from_slice(&folded[at..at + len]),
        }
        at += len;
    }
}

/// Lower-cases typed text by the same rules, for comparison with folded names.
pub fn folded(text: &str) -> Vec<u8> {
    let mut bytes = text.as_bytes().to_vec();
    fold(&mut bytes);
    bytes
}

/// Iterates over code points, including lone surrogates. Malformed bytes yield U+FFFD.
pub fn code_points(bytes: &[u8]) -> impl Iterator<Item = u32> + '_ {
    let mut rest = bytes;
    std::iter::from_fn(move || {
        if rest.is_empty() {
            return None;
        }
        let (cp, len) = decode(rest);
        rest = &rest[len..];
        Some(cp)
    })
}

/// The reverse of [`code_points`].
pub fn encode_all(code_points: &[u32]) -> Vec<u8> {
    let mut out = Vec::new();
    code_points.iter().for_each(|cp| push_code_point(&mut out, *cp));
    out
}

fn next_non_ascii(bytes: &[u8], from: usize) -> Option<usize> {
    let mut at = from;
    while at < bytes.len() {
        let block = &bytes[at..(at + 64).min(bytes.len())];
        if !block.is_ascii() {
            return block.iter().position(|b| !b.is_ascii()).map(|offset| at + offset);
        }
        at += block.len();
    }
    None
}

/// How many bytes the first character of a non-empty name takes.
pub(crate) fn first_len(name: &[u8]) -> usize {
    decode(name).1
}

/// Decodes the first code point of a non-empty slice and returns it with its length.
fn decode(bytes: &[u8]) -> (u32, usize) {
    let first = bytes[0];
    let (len, initial) = match first {
        0x00..=0x7F => return (first as u32, 1),
        0xC2..=0xDF => (2, first as u32 & 0x1F),
        0xE0..=0xEF => (3, first as u32 & 0x0F),
        0xF0..=0xF4 => (4, first as u32 & 0x07),
        _ => return (0xFFFD, 1),
    };
    let mut cp = initial;
    for i in 1..len {
        match bytes.get(i) {
            Some(b) if b & 0xC0 == 0x80 => cp = cp << 6 | (*b as u32 & 0x3F),
            _ => return (0xFFFD, 1),
        }
    }
    (cp, len)
}

pub(crate) fn encoded_len(cp: u32) -> usize {
    match cp {
        0..=0x7F => 1,
        0x80..=0x7FF => 2,
        0x800..=0xFFFF => 3,
        _ => 4,
    }
}

/// Writes `cp` over a slice of exactly its encoded length.
fn encode(cp: u32, out: &mut [u8]) {
    let last = |shift: u32| 0x80 | (cp >> shift & 0x3F) as u8;
    match out {
        [a] => *a = cp as u8,
        [a, b] => (*a, *b) = (0xC0 | (cp >> 6) as u8, last(0)),
        [a, b, c] => (*a, *b, *c) = (0xE0 | (cp >> 12) as u8, last(6), last(0)),
        [a, b, c, d] => (*a, *b, *c, *d) = (0xF0 | (cp >> 18) as u8, last(12), last(6), last(0)),
        _ => {}
    }
}

pub(crate) fn push_code_point(out: &mut Vec<u8>, cp: u32) {
    let start = out.len();
    out.resize(start + encoded_len(cp), 0);
    encode(cp, &mut out[start..]);
}

fn fold_code_point(cp: u32) -> u32 {
    let Some(c) = char::from_u32(cp) else { return cp };
    let mut lower = c.to_lowercase();
    match (lower.next(), lower.next()) {
        (Some(l), None) if encoded_len(l as u32) == encoded_len(cp) && single_upper(l) == Some(cp) => l as u32,
        _ => cp,
    }
}

/// The capital form of a letter, if that is a single character.
fn single_upper(c: char) -> Option<u32> {
    let mut upper = c.to_uppercase();
    match (upper.next(), upper.next()) {
        (Some(u), None) => Some(u as u32),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store(units: &[u16]) -> Vec<u8> {
        let bytes: Vec<u8> = units.iter().flat_map(|u| u.to_le_bytes()).collect();
        let mut out = Vec::new();
        push_utf16le(&mut out, &bytes);
        out
    }

    #[test]
    fn names_survive_the_round_trip() {
        for text in ["report.pdf", "Отчёт за год.docx", "写真.jpg", "party 🎉.png", ""] {
            let units: Vec<u16> = text.encode_utf16().collect();
            let stored = store(&units);
            assert_eq!(stored, text.as_bytes());
            assert_eq!(to_utf16(&stored), units);
        }
    }

    #[test]
    fn lone_surrogates_survive_the_round_trip() {
        for units in [&[0xD800u16][..], &[0x61, 0xDC00, 0x62], &[0xDFFF, 0xD83D, 0xDE00], &[0xD83D]] {
            let stored = store(units);
            assert_eq!(to_utf16(&stored), units);
            assert!(display(&stored).contains(char::REPLACEMENT_CHARACTER));
        }
    }

    #[test]
    fn folding_lowers_every_script_and_keeps_length() {
        for (name, expected) in [
            ("README.TXT", "readme.txt"),
            ("Документы", "документы"),
            ("ЁЛКА", "ёлка"),
            ("ÀÉÎ", "àéî"),
            ("ΑΒΓ", "αβγ"),
            ("mixed Ж and Z", "mixed ж and z"),
        ] {
            let got = folded(name);
            assert_eq!(display(&got), expected);
            assert_eq!(got.len(), name.len());
        }
        // The lower-case Kelvin sign is one byte, the sign itself three: left alone.
        assert_eq!(folded("\u{212A}"), "\u{212A}".as_bytes());
        // U+0130 lower-cases to two characters: left alone.
        assert_eq!(folded("\u{130}"), "\u{130}".as_bytes());
    }

    fn restored(folded: &[u8], capitals: &[u64]) -> Vec<u8> {
        let mut out = Vec::new();
        restore(&mut out, folded, |at| capitals[at / 64] >> (at % 64) & 1 != 0);
        out
    }

    #[test]
    fn folding_can_be_undone_for_every_character() {
        for cp in 1..=0x10_FFFF {
            let mut original = b"xY".to_vec();
            push_code_point(&mut original, cp);
            original.push(b'Z');
            let mut folded = original.clone();
            let capitals = fold(&mut folded);
            assert_eq!(restored(&folded, &capitals), original, "U+{cp:04X}");
            let mut twice = folded.clone();
            assert_eq!(fold(&mut twice), [0], "U+{cp:04X}");
            assert_eq!(twice, folded, "U+{cp:04X}");
        }
    }

    #[test]
    fn folding_long_text_in_parallel() {
        let original = format!("{}Ж{}Я{}", "Ab.".repeat(50_000), "B".repeat(63), "éÉ z".repeat(30_000)).into_bytes();
        let mut folded = original.clone();
        let capitals = fold(&mut folded);
        assert_eq!(folded, String::from_utf8(original.clone()).unwrap().to_lowercase().into_bytes());
        assert_eq!(restored(&folded, &capitals), original);
    }

    #[test]
    fn malformed_bytes_never_panic() {
        for bytes in [&[0xFFu8][..], &[0xE0, 0x80], &[0xF0], &[0xC2, 0x41], &[0x80, 0x80]] {
            let mut copy = bytes.to_vec();
            let capitals = fold(&mut copy);
            assert_eq!(copy.len(), bytes.len());
            assert_eq!(restored(&copy, &capitals), bytes);
            let _ = (display(bytes), to_utf16(bytes));
        }
    }
}
