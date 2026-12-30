//! What the user typed, turned into something the search engine can use.
//!
//! ```text
//! annual report            names containing both words, in any order
//! "annual report"          names containing the exact phrase
//! docs\rep                 names starting with "rep" in a folder whose name ends with "docs"
//! C:\Program Files\Ink     the same from the drive on; up to the last slash it may contain spaces
//! *.pdf   img_????.jpg     names that look exactly like this; * is any text, ? one character
//! ext:pdf,docx  kind:picture  size:>100mb  disk:D  modified:today
//! !draft  !ext:tmp         without these
//! ```
//!
//! A filter that cannot be understood, perhaps because it is still being typed, is ignored and
//! explained in [`Query::notes`].

use std::ops::Range;

use crate::time::{DateTime, Zone, is_valid_date};
use crate::{name, pattern};

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Query {
    /// Lower-case words that must all occur in the name.
    pub words: Vec<Vec<u8>>,
    /// Lower-case [patterns](pattern), each of which must fit the whole name.
    pub patterns: Vec<Vec<u8>>,
    pub paths: Vec<PathPattern>,
    pub filters: Filters,
    /// What must not be the case. None of these is empty.
    pub excluded: Vec<Query>,
    pub notes: Vec<String>,
}

/// `folders[0]\folders[1]\...\name_start`, all in lower case. Parts with placeholders must fit the
/// whole name.
#[derive(Debug, PartialEq, Eq)]
pub struct PathPattern {
    pub folders: Vec<Vec<u8>>,
    pub name_start: Vec<u8>,
    /// Typed with a leading backslash: the first folder's name must match completely.
    pub whole_first: bool,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Filters {
    /// Accepted extensions in lower case without the dot. Empty accepts all.
    pub extensions: Vec<Vec<u8>>,
    /// Accepted kinds. Empty accepts all.
    pub kinds: Vec<Kind>,
    /// Smallest and largest size in bytes.
    pub size: Option<(u64, u64)>,
    /// Earliest and latest modification time in seconds since 1970.
    pub modified: Option<(u32, u32)>,
    /// Drive letters or volume labels in lower case. Empty accepts all.
    pub disks: Vec<Vec<u8>>,
}

/// What `kind:` can ask for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Folder,
    File,
    /// Files with one of these extensions.
    Extension(&'static [&'static str]),
}

const PICTURES: Kind = Kind::Extension(&[
    "jpg", "jpeg", "png", "gif", "webp", "heic", "heif", "avif", "bmp", "tif", "tiff", "svg", "ico", "psd", "raw", "dng", "cr2", "cr3",
    "nef", "arw", "orf", "rw2",
]);
const VIDEOS: Kind =
    Kind::Extension(&["mp4", "mkv", "mov", "avi", "webm", "wmv", "m4v", "mpg", "mpeg", "flv", "3gp", "mts", "m2ts", "vob", "ogv"]);
const MUSIC: Kind = Kind::Extension(&["mp3", "flac", "m4a", "wav", "ogg", "opus", "aac", "wma", "aif", "aiff", "mid", "midi"]);
const DOCUMENTS: Kind = Kind::Extension(&[
    "pdf", "doc", "docx", "docm", "odt", "rtf", "txt", "md", "xls", "xlsx", "xlsm", "ods", "csv", "ppt", "pptx", "odp", "epub", "djvu",
    "tex",
]);
const ARCHIVES: Kind = Kind::Extension(&["zip", "rar", "7z", "tar", "gz", "tgz", "bz2", "xz", "zst", "cab", "iso"]);
const PROGRAMS: Kind = Kind::Extension(&["exe", "lnk", "msi", "msix", "appx", "bat", "cmd", "ps1"]);

/// A beginning is enough if it leaves no doubt.
const KINDS: &[(&str, Kind)] = &[
    ("folders", Kind::Folder),
    ("files", Kind::File),
    ("pictures", PICTURES),
    ("photos", PICTURES),
    ("images", PICTURES),
    ("videos", VIDEOS),
    ("movies", VIDEOS),
    ("music", MUSIC),
    ("audio", MUSIC),
    ("documents", DOCUMENTS),
    ("archives", ARCHIVES),
    ("programs", PROGRAMS),
    ("apps", PROGRAMS),
];

fn parse_kind(text: &str) -> Option<Kind> {
    let text = text.to_lowercase();
    let mut meant = KINDS.iter().filter(|(name, _)| !text.is_empty() && name.starts_with(&text)).map(|(_, kind)| *kind);
    let first = meant.next()?;
    meant.all(|other| other == first).then_some(first)
}

/// Every file is checked against every condition, so a pasted page of text would take long.
const MOST_CONDITIONS: usize = 32;

impl Query {
    pub fn parse(text: &str, now: i64, zone: &dyn Zone) -> Self {
        let mut query = Self::default();
        let mut tokens = tokens(text);
        remove_repeated(&mut tokens, |one, other| (&one.text, one.quoted, one.excluded) == (&other.text, other.quoted, other.excluded));
        if tokens.len() > MOST_CONDITIONS {
            tokens.truncate(MOST_CONDITIONS);
            query.notes.push(format!("only the first {MOST_CONDITIONS} words count"));
        }
        for token in tokens {
            if !token.excluded {
                query.add(&token.text, token.quoted, now, zone);
                continue;
            }
            let mut excluded = Self::default();
            excluded.add(&token.text, token.quoted, now, zone);
            query.notes.append(&mut excluded.notes);
            // Without a condition it would exclude everything.
            if !excluded.is_empty() {
                query.excluded.push(excluded);
            }
        }
        // The same thing twice means nothing more, but would be checked twice.
        remove_repeated(&mut query.words, PartialEq::eq);
        remove_repeated(&mut query.patterns, PartialEq::eq);
        remove_repeated(&mut query.paths, PartialEq::eq);
        remove_repeated(&mut query.excluded, PartialEq::eq);
        query
    }

    /// Adds a condition. A quoted one is never a filter.
    fn add(&mut self, text: &str, quoted: bool, now: i64, zone: &dyn Zone) {
        let filter = (!quoted).then(|| text.split_once(':')).flatten();
        match filter.map(|(key, value)| (key.to_ascii_lowercase(), value)) {
            Some((key, value)) if key == "ext" => {
                let wanted = value.split(',').map(|e| name::folded(e.trim_start_matches('.'))).filter(|e| !e.is_empty());
                let before = self.filters.extensions.len();
                self.filters.extensions.extend(wanted);
                if self.filters.extensions.len() == before {
                    self.notes.push("ext: needs an extension, for example ext:pdf".into());
                }
            }
            Some((key, value)) if key == "size" => match parse_size_range(value) {
                Some((min, max)) => {
                    let (low, high) = self.filters.size.unwrap_or((0, u64::MAX));
                    self.filters.size = Some((low.max(min), high.min(max)));
                }
                None => self.notes.push("size: needs an amount, for example size:>100mb or size:1mb..5mb".into()),
            },
            Some((key, value)) if key == "disk" => {
                let wanted: Vec<_> =
                    value.split(',').map(|d| name::folded(d.trim_end_matches(['\\', ':']))).filter(|d| !d.is_empty()).collect();
                if wanted.is_empty() {
                    self.notes.push("disk: needs a drive letter or label, for example disk:D".into());
                }
                self.filters.disks.extend(wanted);
            }
            Some((key, value)) if key == "modified" => match parse_period(value, now, zone) {
                Some((from, to)) => {
                    let clamp = |t: i64| t.clamp(0, u32::MAX as i64) as u32;
                    let (low, high) = self.filters.modified.unwrap_or((0, u32::MAX));
                    // `to` is the first second after the period. An empty intersection stays empty.
                    self.filters.modified = Some((low.max(clamp(from)), high.min(clamp(to - 1))));
                }
                None => self.notes.push(
                    "modified: needs a period, for example modified:today, modified:7d, modified:2024-05 or modified:>2024-01-31".into(),
                ),
            },
            Some((key, value)) if key == "kind" => {
                for name in value.split(',').filter(|name| !name.is_empty() || value.is_empty()) {
                    match parse_kind(name) {
                        Some(kind) => self.filters.kinds.push(kind),
                        None => self.notes.push(
                            "kind: can be folder, file, picture, video, music, document, archive or program, for example kind:folder"
                                .into(),
                        ),
                    }
                }
            }
            // No name contains a colon, so this can only mean a drive.
            Some((key, value)) if key.len() == 1 && key.as_bytes()[0].is_ascii_alphabetic() && !value.starts_with(['\\', '/']) => {
                self.filters.disks.push(key.into_bytes());
                if !value.is_empty() {
                    self.add(value, true, now, zone);
                }
            }
            _ if text.contains(['\\', '/']) => self.paths.push(PathPattern::parse(text)),
            // Every name fits a star alone, which is how `*.pdf` begins.
            _ if !text.is_empty() && text.bytes().all(|byte| byte == b'*') => {}
            _ if pattern::has_placeholders(text.as_bytes()) => self.patterns.push(name::folded(text)),
            _ => self.words.push(name::folded(text)),
        }
    }

    /// Whether there is anything besides words, patterns and paths, even if it was not understood.
    pub fn has_filters(&self) -> bool {
        self.filters != Filters::default() || !self.excluded.is_empty() || !self.notes.is_empty()
    }

    /// Whether every entry matches.
    pub fn is_empty(&self) -> bool {
        let Self { words, patterns, paths, filters, excluded, notes: _ } = self;
        words.is_empty() && patterns.is_empty() && paths.is_empty() && *filters == Filters::default() && excluded.is_empty()
    }
}

fn remove_repeated<T>(all: &mut Vec<T>, is_same: impl Fn(&T, &T) -> bool) {
    let mut at = 0;
    while at < all.len() {
        if all[..at].iter().any(|other| is_same(other, &all[at])) {
            all.remove(at);
        } else {
            at += 1;
        }
    }
}

impl PathPattern {
    fn parse(text: &str) -> Self {
        let mut parts: Vec<Vec<u8>> = text.split(['\\', '/']).map(name::folded).collect();
        let name_start = parts.pop().unwrap_or_default();
        let whole_first = parts.first().is_some_and(|p| p.is_empty());
        parts.retain(|p| !p.is_empty());
        Self { folders: parts, name_start, whole_first }
    }
}

/// Where the filters in a text are, in bytes, and what they are about: `ext`, `size`, `disk`, `modified`
/// or `kind`. Those that exclude something are left out.
pub fn filters_in(text: &str) -> Vec<(Range<usize>, &'static str)> {
    const KEYS: [&str; 5] = ["ext", "size", "disk", "modified", "kind"];
    let of = |token: Token| {
        let (key, value) = token.text.split_once(':')?;
        let is_drive = key.len() == 1 && key.as_bytes()[0].is_ascii_alphabetic() && !value.starts_with(['\\', '/']);
        let known = KEYS.into_iter().find(|known| known.eq_ignore_ascii_case(key)).or(is_drive.then_some("disk"))?;
        (!token.quoted && !token.excluded).then_some((token.place, known))
    };
    tokens(text).into_iter().filter_map(of).collect()
}

struct Token {
    text: String,
    /// Began with a quotation mark, so it is never a filter.
    quoted: bool,
    /// Began with an exclamation mark.
    excluded: bool,
    /// Where it was, in bytes.
    place: Range<usize>,
}

impl Token {
    /// Begins with a drive, as in `C:\Program`.
    fn is_whole_path(&self) -> bool {
        let start = self.text.as_bytes();
        !self.quoted
            && !self.excluded
            && start.len() > 2
            && start[0].is_ascii_alphabetic()
            && start[1] == b':'
            && b"\\/".contains(&start[2])
    }
}

/// Whether a path that was pasted without quotation marks goes on after a space, as in
/// `C:\Program Files\Ink`. After its last slash, words are words again: `C:\Users report` means that they are
/// anywhere in the name, and the words of a pasted name still find it.
fn continues_path(rest: &str) -> bool {
    // No name contains a colon or a quotation mark, but every filter contains one of them.
    let is_name = |word: &&str| !word.starts_with('!') && !word.contains([':', '"']);
    rest.split_whitespace().take_while(is_name).any(|word| word.contains(['\\', '/']))
}

fn tokens(text: &str) -> Vec<Token> {
    let mut all = Vec::new();
    let mut current: Option<Token> = None;
    let mut in_quotes = false;
    for (at, c) in text.char_indices() {
        let new = |quoted, excluded| Token { text: String::new(), quoted, excluded, place: at..at };
        match c {
            '"' => {
                in_quotes = !in_quotes;
                let token = current.get_or_insert(new(true, false));
                token.quoted |= token.excluded && token.text.is_empty();
            }
            c if c.is_whitespace() && !in_quotes => match &mut current {
                Some(token) if token.is_whole_path() && continues_path(&text[at..]) => token.text.push(c),
                _ => all.extend(current.take()),
            },
            // It separates the names in the index, and there is none in a name.
            '\0' => {}
            '!' if current.is_none() => current = Some(new(false, true)),
            c => current.get_or_insert(new(false, false)).text.push(c),
        }
        if let Some(token) = &mut current {
            token.place.end = at + c.len_utf8();
        }
    }
    all.extend(current);
    // Nothing has been typed yet after a quotation or exclamation mark.
    all.retain(|t| !t.text.is_empty());
    all
}

/// Units follow Windows Explorer: 1 KB is 1024 bytes.
const UNITS: &[(&str, u64)] = &[
    ("kb", 1 << 10),
    ("mb", 1 << 20),
    ("gb", 1 << 30),
    ("tb", 1 << 40),
    ("k", 1 << 10),
    ("m", 1 << 20),
    ("g", 1 << 30),
    ("t", 1 << 40),
    ("b", 1),
];

/// Takes the commas out of a number such as `1,234,567`. In `1,5` and `0,125`, the comma can only be
/// what other languages write instead of a point.
fn without_thousands(number: &str) -> String {
    let mut groups = number.split('.').next().unwrap_or(number).split(',');
    let first = groups.next().unwrap_or("");
    let is_thousands = (1..=3).contains(&first.len()) && !first.starts_with('0') && groups.all(|group| group.len() == 3);
    if is_thousands { number.replace(',', "") } else { number.into() }
}

/// Returns the amount in bytes and the size of the last digit typed, so that `size:5mb` can mean
/// "5 MB when rounded down" rather than one exact byte count.
fn parse_size(text: &str) -> Option<(u64, u64)> {
    let text = text.trim().to_ascii_lowercase();
    let (number, unit) = UNITS.iter().find_map(|(suffix, unit)| Some((text.strip_suffix(suffix)?, *unit))).unwrap_or((&text, 1));
    let number = without_thousands(number);
    let (whole, fraction) = number.split_once(['.', ',']).unwrap_or((&number, ""));
    if whole.is_empty() || !whole.bytes().chain(fraction.bytes()).all(|b| b.is_ascii_digit()) || fraction.len() > 6 {
        return None;
    }
    let scale = 10u64.pow(fraction.len() as u32);
    let digits = format!("{whole}{fraction}").parse::<u64>().ok()?;
    let bytes = u128::from(digits) * u128::from(unit) / u128::from(scale);
    Some((u64::try_from(bytes).ok()?, (unit / scale).max(1)))
}

fn parse_size_range(text: &str) -> Option<(u64, u64)> {
    if let Some((from, to)) = text.split_once("..") {
        let low = if from.is_empty() { 0 } else { parse_size(from)?.0 };
        let high = if to.is_empty() { u64::MAX } else { parse_size(to)?.0 };
        return Some((low, high));
    }
    Some(match comparison(text) {
        (">", rest) => (parse_size(rest)?.0.saturating_add(1), u64::MAX),
        (">=", rest) => (parse_size(rest)?.0, u64::MAX),
        ("<", rest) => match parse_size(rest)?.0 {
            0 => (1, 0),
            limit => (0, limit - 1),
        },
        ("<=", rest) => (0, parse_size(rest)?.0),
        (_, rest) => {
            let (bytes, step) = parse_size(rest)?;
            (bytes, bytes.saturating_add(step - 1))
        }
    })
}

fn comparison(text: &str) -> (&str, &str) {
    let length = [">=", "<=", ">", "<", "="].iter().find(|op| text.starts_with(**op)).map_or(0, |op| op.len());
    text.split_at(length)
}

/// Returns the first second of the period and the first second after it, both in UTC.
fn parse_period(text: &str, now: i64, zone: &dyn Zone) -> Option<(i64, i64)> {
    const FOREVER: i64 = i64::MAX / 2;
    let text = text.trim().to_ascii_lowercase();
    if let Some((from, to)) = text.split_once("..") {
        let low = if from.is_empty() { 0 } else { calendar_period(from, now, zone)?.0 };
        let high = if to.is_empty() { FOREVER } else { calendar_period(to, now, zone)?.1 };
        return Some((low, high));
    }
    match comparison(&text) {
        (">", rest) => Some((calendar_period(rest, now, zone)?.1, FOREVER)),
        (">=", rest) => Some((calendar_period(rest, now, zone)?.0, FOREVER)),
        ("<", rest) => Some((0, calendar_period(rest, now, zone)?.0)),
        ("<=", rest) => Some((0, calendar_period(rest, now, zone)?.1)),
        (_, rest) => calendar_period(rest, now, zone).or_else(|| Some((now - recent(rest)?, FOREVER))),
    }
}

/// `today`, `lastweek`, `2024`, `2024-05` or `2024-05-17`. Weeks begin on Monday.
fn calendar_period(text: &str, now: i64, zone: &dyn Zone) -> Option<(i64, i64)> {
    let local = zone.to_local(now);
    let today = DateTime::midnight(local.year, local.month, local.day);
    let monday = today.plus_days(-today.weekday());
    let month = today.plus_months(0);
    let year = DateTime::midnight(today.year, 1, 1);
    let (from, to) = match text {
        "today" => (today, today.plus_days(1)),
        "yesterday" => (today.plus_days(-1), today),
        "thisweek" => (monday, monday.plus_days(7)),
        "lastweek" => (monday.plus_days(-7), monday),
        "thismonth" => (month, month.plus_months(1)),
        "lastmonth" => (month.plus_months(-1), month),
        "thisyear" => (year, year.plus_months(12)),
        "lastyear" => (year.plus_months(-12), year),
        _ => {
            let mut parts = text.split('-');
            let number = |part: &str, digits: usize| {
                (part.len() <= digits && part.bytes().all(|b| b.is_ascii_digit())).then(|| part.parse::<u32>().ok()).flatten()
            };
            let year_text = parts.next()?;
            let year = number(year_text, 4).filter(|_| year_text.len() == 4)? as i32;
            let month = parts.next().map(|p| number(p, 2).ok_or(())).transpose().ok()?;
            let day = parts.next().map(|p| number(p, 2).ok_or(())).transpose().ok()?;
            if parts.next().is_some() || !is_valid_date(year, month.unwrap_or(1), day.unwrap_or(1)) {
                return None;
            }
            let from = DateTime::midnight(year, month.unwrap_or(1), day.unwrap_or(1));
            match (month, day) {
                (None, _) => (from, from.plus_months(12)),
                (_, None) => (from, from.plus_months(1)),
                _ => (from, from.plus_days(1)),
            }
        }
    };
    Some((zone.to_utc(from), zone.to_utc(to)))
}

/// `12h`, `7d`, `2w`: that long before now, in seconds.
fn recent(text: &str) -> Option<i64> {
    let unit = match text.chars().last()? {
        'h' => 3_600,
        'd' => 86_400,
        'w' => 7 * 86_400,
        _ => return None,
    };
    let count = &text[..text.len() - 1];
    if count.is_empty() || count.len() > 6 || !count.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    Some(count.parse::<i64>().ok()? * unit)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::time::FixedZone;

    /// 26 December 2026, 14:30 in a zone three hours east of UTC. A Saturday.
    const ZONE: FixedZone = FixedZone(3 * 3600);

    fn now() -> i64 {
        ZONE.to_utc(DateTime { hour: 14, minute: 30, ..DateTime::midnight(2026, 12, 26) })
    }

    #[test]
    fn filters_can_be_found_in_the_text() {
        let found = |text: &'static str| filters_in(text).into_iter().map(|(place, key)| (&text[place], key)).collect::<Vec<_>>();
        assert_eq!(found("größe SIZE:>1mb report d:"), [("SIZE:>1mb", "size"), ("d:", "disk")]);
        assert_eq!(
            found(r#"modified:today disk:"my drive"  kind:pic"#),
            [("modified:today", "modified"), (r#"disk:"my drive""#, "disk"), ("kind:pic", "kind")]
        );
        assert!(found(r#""size:1" !ext:tmp c:\size:\x report a!size:2"#).is_empty());
        assert_eq!(found("ext:"), [("ext:", "ext")]);
    }

    fn parse(text: &str) -> Query {
        Query::parse(text, now(), &ZONE)
    }

    fn local(year: i32, month: u32, day: u32) -> u32 {
        ZONE.to_utc(DateTime::midnight(year, month, day)) as u32
    }

    fn words(q: &Query) -> Vec<&str> {
        q.words.iter().map(|w| std::str::from_utf8(w).unwrap()).collect()
    }

    #[test]
    fn whole_paths_may_contain_spaces() {
        let path = |folders: &[&str], start: &str| PathPattern {
            folders: folders.iter().map(|folder| folder.as_bytes().to_vec()).collect(),
            name_start: start.into(),
            whole_first: false,
        };
        let whole = || path(&["c:", "program files", "ink well"], "ink.exe");
        for text in
            [r"C:\Program Files\Ink Well\Ink.exe", r#""C:\Program Files\Ink Well\Ink.exe""#, "  c:/program files/ink well/ink.exe  "]
        {
            assert_eq!(parse(text), Query { paths: vec![whole()], ..Query::default() }, "{text}");
        }
        let query = parse(r"size:>1mb C:\Program Files (x86)\ ext:dll !old");
        assert_eq!(query.paths, [path(&["c:", "program files (x86)"], "")]);
        assert!(
            query.filters.size.is_some() && query.filters.extensions == [b"dll"] && query.excluded.len() == 1 && query.words.is_empty()
        );
        // After the last slash there are words. Other paths end at a space.
        for (text, folders, start, words) in [
            (r"C:\Users report", &["c:"][..], "users", &["report"][..]),
            (r"c:\windows\ notepad exe", &["c:", "windows"], "", &["notepad", "exe"]),
            (r"C:\My Docs\Annual report 2026.docx", &["c:", "my docs"], "annual", &["report", "2026.docx"]),
            (r"docs\rep ort\x", &["docs"], "rep", &[]),
        ] {
            let query = parse(text);
            assert_eq!((&query.paths[0], self::words(&query)), (&path(folders, start), words.to_vec()), "{text}");
        }
        assert_eq!(filters_in(r"C:\Program Files\ ext:dll"), [(18..25, "ext")]);
    }

    #[test]
    fn repeated_conditions_count_once() {
        let query = parse(r#"rep !x a*b Rep docs\rep !x "rep" docs\rep a*b !y"#);
        assert_eq!((query.words.len(), query.patterns.len(), query.paths.len(), query.excluded.len()), (1, 1, 1, 2));
        assert_eq!(parse(&"!zq ".repeat(490)), parse("!zq"));
        // A page of text is not checked word for word.
        let many = |count: usize| parse(&(0..count).map(|i| format!("w{i} ")).collect::<String>());
        assert_eq!((many(32).words.len(), many(32).notes.len()), (32, 0));
        assert_eq!((many(900).words, many(900).notes), (many(32).words, vec!["only the first 32 words count".to_owned()]));
    }

    #[test]
    fn words_and_phrases() {
        assert_eq!(words(&parse("Annual  REPORT")), ["annual", "report"]);
        assert_eq!(words(&parse("\"Annual Report\" 2024")), ["annual report", "2024"]);
        assert_eq!(words(&parse("\"still typing")), ["still typing"]);
        assert_eq!(words(&parse("Отчёт")), ["отчёт"]);
        assert_eq!(words(&parse("\"ext:pdf\"")), ["ext:pdf"]);
        assert!(parse("").is_empty() && parse("  \"\" ").is_empty());
    }

    #[test]
    fn extension_filter() {
        assert_eq!(parse("ext:PDF").filters.extensions, [b"pdf".to_vec()]);
        assert_eq!(parse("ext:.jpg,png").filters.extensions, [b"jpg".to_vec(), b"png".to_vec()]);
        assert_eq!(parse("ext:").notes.len(), 1);
        assert!(parse("ext:").filters.extensions.is_empty());
    }

    #[test]
    fn size_filter() {
        let size = |text: &str| parse(text).filters.size;
        const MB: u64 = 1 << 20;
        assert_eq!(size("size:>100mb"), Some((100 * MB + 1, u64::MAX)));
        assert_eq!(size("size:>=1.5GB"), Some((3 << 29, u64::MAX)));
        assert_eq!(size("size:<1k"), Some((0, 1023)));
        assert_eq!(size("size:<=2kb"), Some((0, 2048)));
        assert_eq!(size("size:5mb"), Some((5 * MB, 6 * MB - 1)));
        assert_eq!(size("size:0"), Some((0, 0)));
        assert_eq!(size("size:1mb..5mb"), Some((MB, 5 * MB)));
        assert_eq!(size("size:..5mb"), Some((0, 5 * MB)));
        assert_eq!(size("size:>1mb size:<2mb"), Some((MB + 1, 2 * MB - 1)));
        for incomplete in ["size:", "size:>", "size:>x", "size:mb", "size:-5", "size:99999999999999999999", "size:1..x"] {
            assert_eq!(size(incomplete), None, "{incomplete}");
            assert_eq!(parse(incomplete).notes.len(), 1, "{incomplete}");
        }
    }

    /// As in `-n 1,000`, and in the numbers that the program prints.
    #[test]
    fn a_comma_before_three_digits_separates_thousands() {
        let size = |text: &str| parse(text).filters.size;
        assert_eq!(size("size:>1,5mb"), size("size:>1.5mb"));
        assert_eq!(size("size:>1,000kb"), size("size:>1000kb"));
        assert_eq!(size("size:1,234,567"), size("size:1234567"));
        assert_eq!(size("size:>1,000.5kb"), size("size:>1000.5kb"));
        assert_eq!(size("size:>0,125gb"), size("size:>128mb"));
        assert_eq!(size("size:>1,0000kb"), size("size:>1kb"));
        assert_eq!((size("size:>1,000,00kb"), size("size:>,000kb")), (None, None));
    }

    #[test]
    fn disk_filter() {
        assert_eq!(parse("disk:D").filters.disks, [b"d".to_vec()]);
        assert_eq!(parse("disk:c:,D:\\").filters.disks, [b"c".to_vec(), b"d".to_vec()]);
        assert_eq!(parse("disk:\"My Passport\"").filters.disks, [b"my passport".to_vec()]);
        assert_eq!(parse("disk:").notes.len(), 1);
    }

    #[test]
    fn modified_filter() {
        let modified = |text: &str| parse(text).filters.modified;
        assert_eq!(modified("modified:today"), Some((local(2026, 12, 26), local(2026, 12, 27) - 1)));
        assert_eq!(modified("modified:yesterday"), Some((local(2026, 12, 25), local(2026, 12, 26) - 1)));
        assert_eq!(modified("modified:thisweek"), Some((local(2026, 12, 21), local(2026, 12, 28) - 1)));
        assert_eq!(modified("modified:lastweek"), Some((local(2026, 12, 14), local(2026, 12, 21) - 1)));
        assert_eq!(modified("modified:thismonth"), Some((local(2026, 12, 1), local(2027, 1, 1) - 1)));
        assert_eq!(modified("modified:lastmonth"), Some((local(2026, 11, 1), local(2026, 12, 1) - 1)));
        assert_eq!(modified("modified:lastyear"), Some((local(2025, 1, 1), local(2026, 1, 1) - 1)));
        assert_eq!(modified("modified:2024"), Some((local(2024, 1, 1), local(2025, 1, 1) - 1)));
        assert_eq!(modified("modified:2024-02"), Some((local(2024, 2, 1), local(2024, 3, 1) - 1)));
        assert_eq!(modified("modified:2024-2-29"), Some((local(2024, 2, 29), local(2024, 3, 1) - 1)));
        assert_eq!(modified("modified:>2024-02"), Some((local(2024, 3, 1), u32::MAX)));
        assert_eq!(modified("modified:<2024-02"), Some((0, local(2024, 2, 1) - 1)));
        assert_eq!(modified("modified:2024-01..2024-03"), Some((local(2024, 1, 1), local(2024, 4, 1) - 1)));
        assert_eq!(modified("modified:7d"), Some((now() as u32 - 7 * 86_400, u32::MAX)));
        for incomplete in
            ["modified:", "modified:tod", "modified:2023-02-29", "modified:20", "modified:d", "modified:2024-13", "modified:д"]
        {
            assert_eq!(modified(incomplete), None, "{incomplete}");
            assert_eq!(parse(incomplete).notes.len(), 1, "{incomplete}");
        }
    }

    #[test]
    fn path_patterns() {
        let pattern = |text: &str| parse(text).paths.pop().unwrap();
        let folders = |p: &PathPattern| p.folders.iter().map(|f| String::from_utf8(f.clone()).unwrap()).collect::<Vec<_>>();
        let p = pattern(r"Docs\Rep");
        assert_eq!((folders(&p), p.name_start.as_slice(), p.whole_first), (vec!["docs".into()], &b"rep"[..], false));
        let p = pattern(r"C:\Users\");
        assert_eq!((folders(&p), p.name_start.as_slice()), (vec!["c:".into(), "users".into()], &b""[..]));
        let p = pattern("/docs/a");
        assert_eq!((folders(&p), p.whole_first), (vec!["docs".into()], true));
    }

    #[test]
    fn unknown_prefixes_are_ordinary_text() {
        assert_eq!(words(&parse("foo:bar")), ["foo:bar"]);
        assert_eq!(parse(r"C:\x").paths.len(), 1);
    }

    #[test]
    fn a_drive_can_be_named_like_in_windows() {
        assert_eq!(parse("C: d:").filters.disks, [b"c".to_vec(), b"d".to_vec()]);
        let q = parse("D:Annual");
        assert_eq!((words(&q), &q.filters.disks[..]), (vec!["annual"], &[b"d".to_vec()][..]));
        assert_eq!(words(&parse("\"d:\"")), ["d:"]);
    }

    #[test]
    fn patterns() {
        let q = parse("*.PDF  img_??.jpg annual");
        assert_eq!((words(&q), &q.patterns[..]), (vec!["annual"], &[b"*.pdf".to_vec(), b"img_??.jpg".to_vec()][..]));
        assert_eq!(parse("\"annual *.pdf\"").patterns, [b"annual *.pdf".to_vec()]);
        assert_eq!(parse(r"docs\*.pdf").paths[0].name_start, b"*.pdf");
        // What leaves out nothing need not be checked, and cannot be excluded.
        assert!(parse("*").is_empty() && parse("**").is_empty() && parse("!*").is_empty() && !parse("?").is_empty());
        assert_eq!(parse("* report"), parse("report"));
    }

    #[test]
    fn kind_filter() {
        let kinds = |text: &str| parse(text).filters.kinds;
        assert_eq!(kinds("kind:folder"), [Kind::Folder]);
        assert_eq!(kinds("kind:Fi"), [Kind::File]);
        assert_eq!(kinds("kind:photo,vid,"), [PICTURES, VIDEOS]);
        for unclear in ["kind:", "kind:f", "kind:p", "kind:folders2", "kind:д", "kind:,"] {
            assert_eq!(kinds(unclear), [], "{unclear}");
            assert!(!parse(unclear).notes.is_empty() || unclear == "kind:,", "{unclear}");
        }
        let Kind::Extension(all) = DOCUMENTS else { panic!() };
        assert!(all.iter().all(|extension| *extension == extension.to_lowercase()));
    }

    #[test]
    fn exclusions() {
        let q = parse("report !draft !\"Old Version\" !ext:tmp !size: ! !\"\"");
        assert_eq!(words(&q), ["report"]);
        assert_eq!(q.excluded.iter().flat_map(words).collect::<Vec<_>>(), ["draft", "old version"]);
        assert_eq!((q.excluded.len(), q.excluded[2].filters.extensions.len(), q.notes.len()), (3, 1, 1));
        // An exclamation mark can be part of a name.
        assert_eq!(words(&parse("wow! \"!important\"")), ["wow!", "!important"]);
        assert_eq!(words(&parse("!\"ext:tmp\"").excluded[0]), ["ext:tmp"]);
        assert!(parse("!").is_empty() && !parse("!a").is_empty());
    }

    #[test]
    fn no_input_panics() {
        let mut random = crate::synth::Random::new(1);
        let pieces = [
            "ext:",
            "size:",
            "modified:",
            "disk:",
            "kind:",
            "c:",
            "!",
            "*",
            "?",
            ">",
            "<",
            "=",
            "..",
            "\"",
            " ",
            "\\",
            "9",
            "2024-",
            "й",
            "🎉",
            "mb",
            ".",
            ",",
            "h",
            "d",
        ];
        for _ in 0..50_000 {
            let text: String = (0..random.below(8)).map(|_| random.pick(&pieces)).collect();
            parse(&text);
        }
    }
}
