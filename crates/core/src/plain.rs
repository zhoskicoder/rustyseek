//! Spelling without accents.
//!
//! The same name can be written in several ways. People leave accents out when they type, and in
//! names from a Mac every accent is a character of its own. So names and typed words are compared
//! in a plain spelling: `отчёт` as `отчет`, `łódź` as `lodz`.
//!
//! For most names, the plain spelling is what the name table contains anyway. The others are kept
//! in [`PlainNames`] as well.

use std::borrow::Cow;
use std::ops::Range;
use std::sync::LazyLock;

use rayon::prelude::*;

use crate::index::{EntryId, make_room, wake};
use crate::name::{self, SEPARATOR};

/// Letters in lower case, by what they are without accents. Made from the decompositions that
/// Unicode defines, with a few letters added that cannot be typed on every keyboard either.
/// `й` is missing on purpose: it is a letter of its own, and `мой` should not find `мои`.
const LETTERS: &[(&str, &str)] = &[
    ("a", "àáâãäåāăąǎǟǡǻȁȃȧḁạảấầẩẫậắằẳẵặ"),
    ("ae", "æǣǽ"),
    ("b", "ḃḅḇ"),
    ("c", "çćĉċčḉ"),
    ("d", "ðďđḋḍḏḑḓ"),
    ("e", "èéêëēĕėęěȅȇȩḕḗḙḛḝẹẻẽếềểễệ"),
    ("f", "ḟ"),
    ("g", "ĝğġģǧǵḡ"),
    ("h", "ĥħȟḣḥḧḩḫẖ"),
    ("i", "ìíîïĩīĭįıǐȉȋḭḯỉị"),
    ("j", "ĵǰ"),
    ("k", "ķǩḱḳḵ"),
    ("l", "ĺļľłḷḹḻḽ"),
    ("m", "ḿṁṃ"),
    ("n", "ñńņňǹṅṇṉṋ"),
    ("o", "òóôõöøōŏőơǒǫǭǿȍȏȫȭȯȱṍṏṑṓọỏốồổỗộớờởỡợ"),
    ("oe", "œ"),
    ("p", "ṕṗ"),
    ("r", "ŕŗřȑȓṙṛṝṟ"),
    ("s", "śŝşšșṡṣṥṧṩ"),
    ("ss", "ß"),
    ("t", "ţťŧțṫṭṯṱẗ"),
    ("th", "þ"),
    ("u", "ùúûüũūŭůűųưǔǖǘǚǜȕȗṳṵṷṹṻụủứừửữự"),
    ("v", "ṽṿ"),
    ("w", "ŵẁẃẅẇẉẘ"),
    ("x", "ẋẍ"),
    ("y", "ýÿŷȳẏẙỳỵỷỹ"),
    ("z", "źżžẑẓẕ"),
    ("´", "´"),
    ("·", "·"),
    ("ʹ", "ʹ"),
    ("α", "άἀἁἂἃἄἅἆἇὰάᾀᾁᾂᾃᾄᾅᾆᾇᾰᾱᾲᾳᾴᾶᾷ"),
    ("ε", "έἐἑἒἓἔἕὲέ"),
    ("η", "ήἠἡἢἣἤἥἦἧὴήᾐᾑᾒᾓᾔᾕᾖᾗῂῃῄῆῇ"),
    ("ι", "ΐίϊἰἱἲἳἴἵἶἷὶίιῐῑῒΐῖῗ"),
    ("ο", "όὀὁὂὃὄὅὸό"),
    ("ρ", "ῤῥ"),
    ("σ", "ς"),
    ("υ", "ΰϋύὐὑὒὓὔὕὖὗὺύῠῡῢΰῦῧ"),
    ("ω", "ώὠὡὢὣὤὥὦὧὼώᾠᾡᾢᾣᾤᾥᾦᾧῲῳῴῶῷ"),
    ("а", "ӑӓ"),
    ("г", "ѓ"),
    ("е", "ѐёӗ"),
    ("ж", "ӂӝ"),
    ("з", "ӟ"),
    ("и", "ѝӣӥ"),
    ("к", "ќ"),
    ("о", "ӧ"),
    ("у", "ўӯӱӳ"),
    ("ч", "ӵ"),
    ("ы", "ӹ"),
    ("э", "ӭ"),
    ("і", "ї"),
    ("ѵ", "ѷ"),
    ("ә", "ӛ"),
    ("ө", "ӫ"),
];

/// Characters of their own that change the letter before them.
const ACCENTS: Range<u32> = 0x300..0x370;

/// Japanese syllables that a Mac writes as two characters, and what they are together.
const VOICED: (&str, &str) = (
    "うかきくけこさしすせそたちつてとはひふへほゝウカキクケコサシスセソタチツテトハヒフヘホワヰヱヲヽ",
    "ゔがぎぐげござじずぜぞだぢづでどばびぶべぼゞヴガギグゲゴザジズゼゾダヂヅデドバビブベボヷヸヹヺヾ",
);
const HALF_VOICED: (&str, &str) = ("はひふへほハヒフヘホ", "ぱぴぷぺぽパピプペポ");

/// For every character of the scripts above, the number of its group in [`LETTERS`] plus one.
static GROUPS: LazyLock<Vec<u8>> = LazyLock::new(|| {
    let mut groups = vec![0; 0x2000];
    for (group, (_, letters)) in (1..).zip(LETTERS) {
        letters.chars().for_each(|letter| groups[letter as usize] = group);
    }
    groups
});

/// Two characters that are written as one. A letter with a mark can be a letter of its own.
fn join(last: u32, next: u32) -> Option<u32> {
    let find = |(apart, together): (&str, &str)| {
        let at = apart.chars().position(|c| c as u32 == last)?;
        together.chars().nth(at).map(|c| c as u32)
    };
    match next {
        0x306 if last == 'и' as u32 => Some('й' as u32),
        0x3099 => find(VOICED),
        0x309A => find(HALF_VOICED),
        // A Korean syllable: a consonant, a vowel, and perhaps another consonant.
        0x1161..=0x1175 if (0x1100..=0x1112).contains(&last) => Some(0xAC00 + ((last - 0x1100) * 21 + (next - 0x1161)) * 28),
        0x11A8..=0x11C2 if (0xAC00..=0xD7A3).contains(&last) && (last - 0xAC00).is_multiple_of(28) => Some(last + next - 0x11A7),
        _ => None,
    }
}

/// The plain spelling of a name in lower case. It never takes more bytes than the name.
pub fn plain(folded: &[u8]) -> Cow<'_, [u8]> {
    let mut out = Vec::new();
    if spell(folded, &mut out) { out.into() } else { folded.into() }
}

/// Writes the plain spelling of a name to `out`, and returns whether it is a different one.
fn spell(folded: &[u8], out: &mut Vec<u8>) -> bool {
    out.clear();
    if folded.is_ascii() {
        return false;
    }
    let groups = &**GROUPS;
    let mut last = 0;
    let mut add = |c: u32| {
        if let Some(joined) = join(last, c) {
            out.truncate(out.len() - name::encoded_len(last));
            name::push_code_point(out, joined);
            last = joined;
        } else if let Some(group) = groups.get(c as usize).copied().filter(|group| *group > 0) {
            let letters = LETTERS[usize::from(group) - 1].0;
            out.extend(letters.as_bytes());
            last = letters.chars().next_back().map_or(0, |c| c as u32);
        } else if !ACCENTS.contains(&c) {
            name::push_code_point(out, c);
            last = c;
        }
    };
    for c in name::code_points(folded) {
        match char::from_u32(c) {
            // One of the few that could not be put in lower case without changing the length.
            Some(capital) if c >= 0x80 && capital.is_uppercase() => capital.to_lowercase().for_each(|c| add(c as u32)),
            _ => add(c),
        }
    }
    // It can only be longer if there are bytes in the name that are not text.
    out.len() <= folded.len() && out != folded
}

/// The names that have a plain spelling of their own.
#[derive(Clone, Default)]
pub(crate) struct PlainNames {
    /// One bit per row of the index: whether its name is in here. Rows after the end are not.
    is_here: Vec<u64>,
    /// The rows of the index, in ascending order.
    rows: Vec<EntryId>,
    /// As in the name table: a separator before and after each name.
    pub names: Vec<u8>,
    /// As in the name table: where each name begins, and where the next one would.
    pub starts: Vec<u32>,
}

impl PlainNames {
    /// `names` and `starts` are the name table and its offsets.
    pub fn new(names: &[u8], starts: &[u32]) -> Self {
        /// Rows per unit of parallel work.
        const PART: usize = 1 << 12;
        let rows = starts.len() - 1;
        let parts: Vec<(Vec<EntryId>, Vec<u8>, Vec<u32>)> = (0..rows.div_ceil(PART))
            .into_par_iter()
            .map(|part| {
                let range = part * PART..((part + 1) * PART).min(rows);
                let (mut found, mut text, mut lengths, mut spelling) = (Vec::new(), Vec::new(), Vec::new(), Vec::new());
                if names[starts[range.start] as usize..starts[range.end] as usize].is_ascii() {
                    return (found, text, lengths);
                }
                for row in range {
                    if spell(&names[starts[row] as usize..starts[row + 1] as usize - 1], &mut spelling) {
                        found.push(row as EntryId);
                        text.extend(&spelling);
                        text.push(SEPARATOR);
                        lengths.push(spelling.len() as u32 + 1);
                    }
                }
                (found, text, lengths)
            })
            .collect();
        let count = parts.iter().map(|(found, ..)| found.len()).sum();
        if count == 0 {
            return Self::default();
        }
        let mut this = Self {
            is_here: vec![0; rows.div_ceil(64)],
            rows: Vec::with_capacity(count),
            names: Vec::with_capacity(1 + parts.iter().map(|(_, text, _)| text.len()).sum::<usize>()),
            starts: Vec::with_capacity(count + 1),
        };
        this.names.push(SEPARATOR);
        this.starts.push(1);
        for (found, text, lengths) in parts {
            found.iter().for_each(|row| this.is_here[*row as usize / 64] |= 1 << (row % 64));
            this.rows.extend(found);
            this.names.extend(text);
            let mut end = this.starts[this.starts.len() - 1];
            this.starts.extend(lengths.iter().map(|length| {
                end += length;
                end
            }));
        }
        this
    }

    /// Adds a row of the index that comes after all others.
    pub fn push(&mut self, row: EntryId, folded_name: &[u8]) {
        let mut spelling = Vec::new();
        if !spell(folded_name, &mut spelling) {
            return;
        }
        if self.starts.is_empty() {
            self.names.push(SEPARATOR);
            self.starts.push(1);
        }
        let words = row as usize / 64 + 1;
        let missing = words.saturating_sub(self.is_here.len());
        make_room(&mut self.is_here, missing);
        self.is_here.resize(self.is_here.len() + missing, 0);
        self.is_here[words - 1] |= 1 << (row % 64);
        make_room(&mut self.rows, 1);
        self.rows.push(row);
        make_room(&mut self.names, spelling.len() + 1);
        self.names.extend(spelling);
        self.names.push(SEPARATOR);
        make_room(&mut self.starts, 1);
        // No spelling is longer than the name, and all names together have less than 4 GB.
        self.starts.push(self.names.len() as u32);
    }

    pub fn len(&self) -> usize {
        self.rows.len()
    }

    /// Whether the name of this row is in here.
    pub fn has(&self, row: EntryId) -> bool {
        self.is_here.get(row as usize / 64).is_some_and(|word| word >> (row % 64) & 1 != 0)
    }

    /// The row of the index and the spelling at a position in this table.
    pub fn at(&self, at: usize) -> (EntryId, &[u8]) {
        (self.rows[at], &self.names[self.starts[at] as usize..self.starts[at + 1] as usize - 1])
    }

    pub fn get(&self, row: EntryId) -> Option<&[u8]> {
        if !self.has(row) {
            return None;
        }
        self.rows.binary_search(&row).ok().map(|at| self.at(at).1)
    }

    pub fn wake(&self) {
        wake(&self.is_here);
        wake(&self.rows);
        wake(&self.names);
        wake(&self.starts);
    }

    pub fn heap_bytes(&self) -> usize {
        self.is_here.capacity() * 8 + self.rows.capacity() * 4 + self.names.capacity() + self.starts.capacity() * 4
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::synth::Random;

    fn spelled(text: &str) -> String {
        String::from_utf8(plain(&name::folded(text)).into_owned()).unwrap()
    }

    #[test]
    fn accents_are_left_out() {
        for (name, expected) in [
            ("report.pdf", "report.pdf"),
            ("Résumé.PDF", "resume.pdf"),
            ("Отчёт", "отчет"),
            ("Їжак", "іжак"),
            ("Łódź", "lodz"),
            ("Đường phố", "duong pho"),
            ("İstanbul ISPARTA ısparta", "istanbul isparta isparta"),
            ("Straße STRASSE Straẞe", "strasse strasse strasse"),
            ("Œuvre Ærø", "oeuvre aero"),
            ("ΟΔΟΣ οδός", "οδοσ οδοσ"),
            ("\u{212A}elvin \u{212B}ngström", "kelvin angstrom"),
            ("写真 🎉", "写真 🎉"),
        ] {
            assert_eq!(spelled(name), expected);
        }
    }

    #[test]
    fn some_letters_with_a_mark_are_letters_of_their_own() {
        assert_eq!(spelled("Мой Йогурт"), "мой йогурт");
        assert_eq!(spelled("Мои\u{306} И\u{306}огурт"), "мой йогурт");
        assert_eq!(spelled("か\u{3099}き ハ\u{309A}ン"), "がき パン");
        assert_eq!(spelled("\u{1112}\u{1161}\u{11AB}\u{1100}\u{1173}\u{11AF}"), "한글");
        // A mark that fits no letter stays, and so does everything after it.
        assert_eq!(spelled("か\u{309A}\u{11A8}"), "か\u{309A}\u{11A8}");
    }

    /// As it is on a Mac: e and then an accent.
    #[test]
    fn it_makes_no_difference_how_an_accent_is_stored() {
        for (together, apart) in [
            ("résumé", "re\u{301}sume\u{301}"),
            ("отчёт", "отче\u{308}т"),
            ("đường", "đu\u{31B}o\u{31B}\u{300}ng"),
            ("schön", "scho\u{308}n"),
            ("ế", "e\u{302}\u{301}"),
            ("ΐ", "ι\u{308}\u{301}"),
        ] {
            assert_eq!(spelled(together), spelled(apart));
        }
    }

    #[test]
    fn the_table_of_letters_is_consistent() {
        let mut seen = std::collections::HashSet::new();
        for (plain_letters, letters) in LETTERS {
            assert_eq!(spelled(plain_letters), *plain_letters);
            for letter in letters.chars() {
                assert!(letter.to_lowercase().eq([letter]) && seen.insert(letter), "{letter}");
                assert_eq!(spelled(&letter.to_string()), *plain_letters);
            }
        }
        assert!(LETTERS.len() < 255 && seen.len() > 400);
        for (apart, together) in [VOICED, HALF_VOICED] {
            assert_eq!(apart.chars().count(), together.chars().count());
        }
    }

    #[test]
    fn every_character_can_be_spelled() {
        for cp in 1..=0x10_FFFF {
            let mut folded = b"x".to_vec();
            name::push_code_point(&mut folded, cp);
            folded.push(b'z');
            name::fold(&mut folded);
            let once = plain(&folded).into_owned();
            assert!(once.len() <= folded.len() && once.starts_with(b"x") && once.ends_with(b"z"), "U+{cp:04X}");
            assert_eq!(plain(&once), once, "U+{cp:04X}");
        }
        // Not text at all. A question mark for each of these would make the name longer.
        assert_eq!(plain(b"\xFF\xFFa"), &b"\xFF\xFFa"[..]);
    }

    #[test]
    fn the_names_in_the_table_are_the_ones_that_differ() {
        let mut random = Random::new(3);
        let parts = ["a", "é", "e\u{301}", "ж", "ё", "й", "中", "-", "x"];
        for count in [0, 1, 63, 64, 65, 4095, 4096, 4097, 20_000] {
            let mut names = vec![SEPARATOR];
            let mut starts = vec![1];
            let mut pushed = PlainNames::default();
            for row in 0..count {
                // Long runs without any accents too.
                let few = row % 9000 < 4500;
                let text: String = (0..random.below(6)).map(|_| if few { "a" } else { random.pick(&parts) }).collect();
                names.extend(text.bytes());
                names.push(SEPARATOR);
                starts.push(names.len() as u32);
                pushed.push(row, text.as_bytes());
            }
            let table = PlainNames::new(&names, &starts);
            let mut at = 0;
            for row in 0..count {
                let name = &names[starts[row as usize] as usize..starts[row as usize + 1] as usize - 1];
                let expected = plain(name);
                let differs = *expected != *name;
                assert_eq!((table.has(row), pushed.has(row)), (differs, differs));
                assert_eq!(table.get(row), differs.then_some(&*expected));
                if differs {
                    assert_eq!(table.at(at), (row, &*expected));
                    at += 1;
                }
            }
            assert_eq!((table.len(), table.has(count), table.has(count + 1000)), (at, false, false));
            assert_eq!((&pushed.rows, &pushed.names, &pushed.starts), (&table.rows, &table.names, &table.starts));
        }
    }
}
