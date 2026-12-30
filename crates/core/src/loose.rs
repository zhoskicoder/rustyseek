//! Compares a query with names that are not in an index: apps, Windows settings, and files that
//! were opened before.

use std::ops::Range;

use memchr::memmem;

use crate::name;
use crate::plain::plain;
use crate::query::Query;
use crate::similar::Similar;

/// The words of a query, ready to be compared with many names.
pub struct Words {
    all: Vec<(Vec<u8>, Option<Similar>)>,
}

impl Words {
    /// `None` if the query is empty or asks for something that only files have.
    pub fn new(query: &Query) -> Option<Self> {
        if query.has_filters() || !query.patterns.is_empty() || !query.paths.is_empty() {
            return None;
        }
        let plain = query.words.iter().map(|word| plain(word).into_owned()).filter(|word| !word.is_empty());
        let all: Vec<_> = plain.map(|word| (word.clone(), Similar::new(&word))).collect();
        (!all.is_empty()).then_some(Self { all })
    }

    /// How well a name fits, on the scale of [`Hit::score`](crate::Hit::score): up to 1,000, and at
    /// least 550 if every word is the beginning of a word in it. Every word must occur in the name
    /// or in `also`, which holds other words for the same thing, separated by spaces.
    pub fn rate(&self, name: &str, also: &str) -> Option<i32> {
        let (name, also) = (name::folded(name), name::folded(also));
        let (name, also) = (plain(&name), plain(&also));
        let mut points = 0;
        for (word, similar) in &self.all {
            let in_name = points_in(word, &name).or_else(|| points_joined(word, &name));
            points += match in_name.max(points_among(word, &also)) {
                Some(points) => points,
                None => {
                    let errors = similar.as_ref()?.errors(&name)?;
                    400 - 150 * errors as i32 + coverage(word, &name)
                }
            };
        }
        Some(points / self.all.len() as i32)
    }
}

/// Letters and digits of any language.
fn is_letter(byte: u8) -> bool {
    !byte.is_ascii() || byte.is_ascii_alphanumeric()
}

/// `wifi` for Wi-Fi, and `onenote` for One Note: the word begins where one in the name does and goes on
/// over what separates them.
fn points_joined(word: &[u8], name: &[u8]) -> Option<i32> {
    if word.len() < 3 || !word.iter().all(|byte| is_letter(*byte)) {
        return None;
    }
    let starts = (0..name.len()).filter(|at| is_letter(name[*at]) && (*at == 0 || !is_letter(name[at - 1])));
    let fits = |at: &usize| {
        let mut letters = name[*at..].iter().filter(|byte| is_letter(**byte));
        word.iter().all(|letter| letters.next() == Some(letter))
    };
    let at = starts.into_iter().find(fits)?;
    Some(if at == 0 { 720 } else { 540 } + coverage(word, name) / 2)
}

/// For other words for the same thing. The beginning is enough if it has three letters.
fn points_among(word: &[u8], also: &[u8]) -> Option<i32> {
    let is_long = name::code_points(word).count() >= 3;
    let fits = also.split(|byte| *byte == b' ').filter(|other| other.starts_with(word));
    fits.map(|other| if is_long || other == word { 550 + coverage(word, other) / 10 } else { 450 }).max()
}

fn points_in(word: &[u8], name: &[u8]) -> Option<i32> {
    if word == name {
        return Some(1_000);
    }
    let starts_word = |at: usize| at == 0 || !is_letter(name[at - 1]);
    let mut best = None;
    for at in memmem::find_iter(name, word) {
        let whole = name.get(at + word.len()).is_none_or(|next| !is_letter(*next));
        let points = match at {
            0 => 750 + 50 * whole as i32,
            at if starts_word(at) => 550 + 50 * whole as i32,
            _ => 300,
        };
        best = best.max(Some(points + coverage(word, name)));
    }
    // `vsc` for Visual Studio Code.
    let mut initials = (0..name.len()).filter(|at| is_letter(name[*at]) && starts_word(*at)).map(|at| name[at]);
    if word.len() > 1 && word.iter().all(|letter| initials.next() == Some(*letter)) {
        best = best.max(Some(650));
    }
    best
}

fn coverage(word: &[u8], name: &[u8]) -> i32 {
    (100 * word.len() / name.len().max(1)).min(100) as i32
}

/// Where the words of a query are in a name, for showing why it was found. Byte positions, in order
/// and not overlapping. Empty if it is only similar.
pub fn marks(query: &Query, text: &str) -> Vec<Range<usize>> {
    // Folding does not change any lengths.
    let folded = name::folded(text);
    let is_boundary = |range: &Range<usize>| text.is_char_boundary(range.start) && text.is_char_boundary(range.end);
    let of_paths = query.paths.iter().map(|path| &path.name_start);
    let words = query.words.iter().chain(of_paths).filter(|word| !word.is_empty());
    let without_accents = std::cell::OnceCell::new();
    let mut all: Vec<Range<usize>> = words
        .flat_map(|word| {
            let mut places: Vec<_> = memmem::find_iter(&folded, word).map(|at| at..at + word.len()).filter(is_boundary).collect();
            if places.is_empty() && !text.is_ascii() {
                let (spelling, places_of) = without_accents.get_or_init(|| spelled_out(text, &folded));
                let word = plain(word);
                places.extend(memmem::find_iter(spelling, &word).map(|at| places_of[at].start..places_of[at + word.len() - 1].end));
            }
            places
        })
        .collect();
    all.sort_by_key(|range| range.start);
    let mut merged: Vec<Range<usize>> = Vec::new();
    for range in all {
        match merged.last_mut() {
            Some(last) if range.start <= last.end => last.end = last.end.max(range.end),
            _ => merged.push(range),
        }
    }
    merged
}

/// A name without accents, and for each byte of that, where its letter is in the name.
fn spelled_out(text: &str, folded: &[u8]) -> (Vec<u8>, Vec<Range<usize>>) {
    let (mut spelling, mut places) = (Vec::new(), Vec::new());
    for (at, letter) in text.char_indices() {
        let place = at..at + letter.len_utf8();
        let plain = plain(&folded[place.clone()]);
        spelling.extend_from_slice(&plain);
        places.extend(std::iter::repeat_n(place, plain.len()));
    }
    (spelling, places)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::time::FixedZone;

    fn query(text: &str) -> Query {
        Query::parse(text, 0, &FixedZone(0))
    }

    fn best<'a>(text: &str, names: &[&'a str]) -> Vec<&'a str> {
        let words = Words::new(&query(text)).unwrap();
        let mut rated: Vec<_> = names.iter().filter_map(|name| Some((words.rate(name, "")?, *name))).collect();
        rated.sort_by_key(|(points, _)| -points);
        rated.into_iter().map(|(_, name)| name).collect()
    }

    #[test]
    fn apps_are_found_by_beginnings_initials_and_with_mistakes() {
        let apps = ["Notepad", "Notepad++", "Visual Studio Code", "Visual Studio 2022", "Code Writer", "Paint", "Microsoft Edge"];
        assert_eq!(best("notepad", &apps), ["Notepad", "Notepad++"]);
        assert_eq!(best("code", &apps), ["Code Writer", "Visual Studio Code"]);
        assert_eq!(best("vsc", &apps)[0], "Visual Studio Code");
        assert_eq!(best("notpead", &apps)[0], "Notepad");
        assert_eq!(best("edge", &apps), ["Microsoft Edge"]);
        assert_eq!(best("studio visual", &apps).len(), 2);
        assert!(best("zzz", &apps).is_empty());
    }

    #[test]
    fn spaces_and_hyphens_can_be_left_out() {
        let names = ["Wi-Fi", "One Note", "Snip & Sketch", "Media Player", "Sign-in options"];
        assert_eq!(best("wifi", &names), ["Wi-Fi"]);
        assert_eq!(best("onenote", &names), ["One Note"]);
        assert_eq!(best("mediapl", &names), ["Media Player"]);
        assert_eq!(best("signin opt", &names), ["Sign-in options"]);
        assert_eq!(best("snipsketch", &names), ["Snip & Sketch"]);
        // It has to begin with a word.
        assert!(points_joined(b"diaplayer", b"media player").is_none());
    }

    #[test]
    fn other_words_count_less_than_the_name() {
        let words = Words::new(&query("wifi")).unwrap();
        let (by_name, by_word) = (words.rate("WiFi", "").unwrap(), words.rate("Network", "wifi internet").unwrap());
        assert!(by_name > by_word && by_word > 400, "{by_name} {by_word}");
        assert!(words.rate("Sound", "volume speaker").is_none());
        // How many other words there are makes no difference.
        let rate = |text: &str, more: &str| Words::new(&query(text)).unwrap().rate("Display", &format!("screen hdr brightness ip{more}"));
        for (text, is_enough) in [("screen", true), ("bri", true), ("br", false), ("ip", true), ("hdr bright", true), ("яркость", true)]
        {
            let points = rate(text, &" яркость экрана".repeat(20)).unwrap();
            assert!((points >= 550) == is_enough && points <= 560, "{text}: {points}");
            assert!(text == "яркость" || rate(text, "") == Some(points));
        }
    }

    #[test]
    fn only_words_can_mean_an_app() {
        for text in ["", "ext:exe", "size:>1mb code", "*.exe", r"c:\win", "!code"] {
            assert!(Words::new(&query(text)).is_none(), "{text}");
        }
    }

    #[test]
    fn marks_show_where_the_words_are() {
        let marked = |words: &str, name: &str| -> Vec<(usize, usize)> {
            marks(&query(words), name).into_iter().map(|range| (range.start, range.end)).collect()
        };
        assert_eq!(marked("port rep", "Report from the airport.PDF"), [(0, 6), (19, 23)]);
        assert_eq!(marked("ОТЧ", "Мой отчёт"), [(7, 13)]);
        // Without accents, as it is found.
        assert_eq!(marked("отчет", "Мой отчёт.txt"), [(7, 17)]);
        assert_eq!(marked("resume strasse", "Résumé Straße.pdf"), [(0, 8), (9, 16)]);
        assert_eq!(marked("resume", "Re\u{301}sume\u{301} 2"), [(0, 8)]);
        assert_eq!(marked("é", "Résumé e"), [(1, 3), (6, 8)]);
        assert_eq!(marked(r"docs\rep", "report"), [(0, 3)]);
        assert!(marked("reprot", "report").is_empty() && marked("", "report").is_empty());
    }
}
