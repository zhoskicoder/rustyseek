//! What the user typed, turned into something the search engine can use.
//!
//! ```text
//! annual report            names containing both words, in any order
//! "annual report"          names containing the exact phrase
//! docs\rep                 names starting with "rep" in a folder whose name ends with "docs"
//! ext:pdf,docx  size:>100mb  disk:D  modified:today
//! ```
//!
//! A filter that cannot be understood, perhaps because it is still being typed, is ignored and
//! explained in [`Query::notes`].

use crate::name;
use crate::time::{DateTime, Zone, is_valid_date};

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Query {
    /// Lower-case words that must all occur in the name.
    pub words: Vec<Vec<u8>>,
    pub paths: Vec<PathPattern>,
    pub filters: Filters,
    pub notes: Vec<String>,
}

/// `folders[0]\folders[1]\...\name_start`, all in lower case.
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
    /// Smallest and largest size in bytes.
    pub size: Option<(u64, u64)>,
    /// Earliest and latest modification time in seconds since 1970.
    pub modified: Option<(u32, u32)>,
    /// Drive letters or volume labels in lower case. Empty accepts all.
    pub disks: Vec<Vec<u8>>,
}

impl Query {
    pub fn parse(text: &str, now: i64, zone: &dyn Zone) -> Self {
        let mut query = Self::default();
        for token in tokens(text) {
            let filter = (!token.quoted).then(|| token.text.split_once(':')).flatten();
            match filter.map(|(key, value)| (key.to_ascii_lowercase(), value)) {
                Some((key, value)) if key == "ext" => {
                    let wanted = value.split(',').map(|e| name::folded(e.trim_start_matches('.'))).filter(|e| !e.is_empty());
                    let before = query.filters.extensions.len();
                    query.filters.extensions.extend(wanted);
                    if query.filters.extensions.len() == before {
                        query.notes.push("ext: needs an extension, for example ext:pdf".into());
                    }
                }
                Some((key, value)) if key == "size" => match parse_size_range(value) {
                    Some((min, max)) => {
                        let (low, high) = query.filters.size.unwrap_or((0, u64::MAX));
                        query.filters.size = Some((low.max(min), high.min(max)));
                    }
                    None => query.notes.push("size: needs an amount, for example size:>100mb or size:1mb..5mb".into()),
                },
                Some((key, value)) if key == "disk" => {
                    let wanted: Vec<_> =
                        value.split(',').map(|d| name::folded(d.trim_end_matches(['\\', ':']))).filter(|d| !d.is_empty()).collect();
                    if wanted.is_empty() {
                        query.notes.push("disk: needs a drive letter or label, for example disk:D".into());
                    }
                    query.filters.disks.extend(wanted);
                }
                Some((key, value)) if key == "modified" => match parse_period(value, now, zone) {
                    Some((from, to)) => {
                        let clamp = |t: i64| t.clamp(0, u32::MAX as i64) as u32;
                        let (low, high) = query.filters.modified.unwrap_or((0, u32::MAX));
                        // `to` is the first second after the period. An empty intersection stays empty.
                        query.filters.modified = Some((low.max(clamp(from)), high.min(clamp(to - 1))));
                    }
                    None => query.notes.push(
                        "modified: needs a period, for example modified:today, modified:7d, modified:2024-05 or modified:>2024-01-31"
                            .into(),
                    ),
                },
                _ if token.text.contains(['\\', '/']) => query.paths.push(PathPattern::parse(&token.text)),
                _ => query.words.push(name::folded(&token.text)),
            }
        }
        query
    }

    /// Whether every entry matches.
    pub fn is_empty(&self) -> bool {
        self.words.is_empty() && self.paths.is_empty() && self.filters == Filters::default()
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

struct Token {
    text: String,
    /// Began with a quotation mark, so it is never a filter.
    quoted: bool,
}

fn tokens(text: &str) -> Vec<Token> {
    let mut all = Vec::new();
    let mut current: Option<Token> = None;
    let mut in_quotes = false;
    for c in text.chars() {
        match c {
            '"' => {
                in_quotes = !in_quotes;
                current.get_or_insert(Token { text: String::new(), quoted: true });
            }
            c if c.is_whitespace() && !in_quotes => all.extend(current.take()),
            c => current.get_or_insert(Token { text: String::new(), quoted: false }).text.push(c),
        }
    }
    all.extend(current);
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

/// Returns the amount in bytes and the size of the last digit typed, so that `size:5mb` can mean
/// "5 MB when rounded down" rather than one exact byte count.
fn parse_size(text: &str) -> Option<(u64, u64)> {
    let text = text.trim().to_ascii_lowercase();
    let (number, unit) = UNITS.iter().find_map(|(suffix, unit)| Some((text.strip_suffix(suffix)?, *unit))).unwrap_or((&text, 1));
    let (whole, fraction) = number.split_once(['.', ',']).unwrap_or((number, ""));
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
    fn no_input_panics() {
        let mut random = crate::synth::Random::new(1);
        let pieces = [
            "ext:",
            "size:",
            "modified:",
            "disk:",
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
