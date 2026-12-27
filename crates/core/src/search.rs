//! The search engine: a parallel pass over the name table.
//!
//! A query is reduced to one byte sequence that every match must contain. The map in [`skip`]
//! rules out most of the name table, vectorised substring search finds the sequence in the rest,
//! and only names that contain it are examined further.

use std::borrow::Borrow;
use std::cmp::Ordering;
use std::sync::atomic::{AtomicI32, Ordering::Relaxed};

use memchr::memmem::Finder;
use rayon::prelude::*;

use crate::index::{EntryId, ROOT, VolumeIndex};
use crate::name::{self, SEPARATOR};
use crate::query::{Filters, PathPattern, Query};
use crate::similar::Similar;
use crate::skip::{self, SLAB};

/// With at least this many exact matches, similar names are not searched for.
const ENOUGH: u64 = 10;
/// The most that [`Matcher::standing`] can add to a score.
const BEST_STANDING: i32 = 120;
/// The score of a match that is certain not to be shown. It only counts.
const HOPELESS: i32 = i32::MIN;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Sort {
    Relevance,
    Name,
    /// Largest first.
    Size,
    /// Newest first.
    Modified,
    /// By drive, then by name.
    Disk,
}

#[derive(Clone, Debug)]
pub struct Options {
    pub sort: Sort,
    pub reverse: bool,
    /// Results to skip, for scrolling.
    pub offset: usize,
    pub limit: usize,
    pub show_hidden: bool,
    /// Also look for names with small typing mistakes when there are few exact matches.
    pub similar: bool,
    /// The current time, for ranking recent files higher.
    pub now: u32,
}

impl Default for Options {
    fn default() -> Self {
        Self { sort: Sort::Relevance, reverse: false, offset: 0, limit: 100, show_hidden: true, similar: true, now: 0 }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Hit {
    /// Position in [`Catalog::volumes`].
    pub volume: u32,
    pub entry: EntryId,
    pub score: i32,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Results {
    /// Best first.
    pub hits: Vec<Hit>,
    /// Entries that match exactly, including those beyond `limit`.
    pub total: u64,
    /// Entries that match only with a typing mistake. They follow all exact matches.
    pub similar: u64,
}

/// Searches one slab of a volume and reports each match with its score.
type Scan<'a> = dyn Fn(&VolumeIndex, usize, &mut dyn FnMut(EntryId, i32)) + Sync + 'a;

/// All indexed volumes, or references to them.
pub struct Catalog<V = VolumeIndex> {
    pub volumes: Vec<V>,
}

impl<V: Borrow<VolumeIndex>> Catalog<V> {
    /// Files and folders across all volumes.
    pub fn len(&self) -> usize {
        self.volumes.iter().map(|v| v.borrow().len() - 1).sum()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn volume(&self, hit: &Hit) -> &VolumeIndex {
        self.volumes[hit.volume as usize].borrow()
    }

    pub fn search(&self, query: &Query, options: &Options) -> Results {
        let volumes: Vec<&VolumeIndex> = self.volumes.iter().map(Borrow::borrow).collect();
        let matcher = Matcher::new(query, options);
        let has_terms = !matcher.words.is_empty() || !matcher.paths.is_empty();
        let order = Order {
            volumes: &volumes,
            // Without words there is nothing to rank by; the newest files are the most useful.
            sort: if options.sort == Sort::Relevance && !has_terms { Sort::Modified } else { options.sort },
            reverse: options.reverse,
            keep: options.offset.saturating_add(options.limit),
            floor: AtomicI32::new(i32::MIN),
        };
        let jobs: Vec<(u32, usize)> = volumes
            .iter()
            .enumerate()
            .filter(|(_, volume)| query.filters.accepts_disk(volume))
            .flat_map(|(v, volume)| (0..volume.rows().div_ceil(SLAB)).map(move |slab| (v as u32, slab)))
            .collect();
        let run = |scan: &Scan| {
            jobs.par_iter()
                .fold(
                    || Best::new(&order),
                    |mut best, (v, slab)| {
                        scan(volumes[*v as usize], *slab, &mut |entry, score| best.push(Hit { volume: *v, entry, score }));
                        best
                    },
                )
                .reduce(|| Best::new(&order), Best::merge)
        };

        let mut best = run(&|volume, slab, found| matcher.scan(volume, slab, &order.floor, found));
        let total = best.count;
        let mut similar = 0;
        if options.similar
            && total < ENOUGH
            && let Some(guide) = matcher.guide()
        {
            let near = run(&|volume, slab, found| matcher.scan_similar(guide, volume, slab, &order.floor, found));
            similar = near.count;
            best = best.merge(near);
        }
        Results { hits: best.into_page(options.offset), total, similar }
    }
}

impl Filters {
    fn accepts_disk(&self, volume: &VolumeIndex) -> bool {
        let label = name::folded(&volume.meta.label);
        let root = &volume.root_name;
        self.disks.is_empty()
            || self.disks.iter().any(|d| *d == label || d == root || (root.len() == 2 && root[1] == b':' && d[..] == root[..1]))
    }

    fn accepts(&self, volume: &VolumeIndex, entry: EntryId) -> bool {
        if let Some((from, to)) = self.modified {
            let modified = volume.modified(entry);
            if modified == 0 || modified < from || modified > to {
                return false;
            }
        }
        if self.size.is_none() && self.extensions.is_empty() {
            return true;
        }
        // Folders have neither a size nor an extension.
        if volume.is_dir(entry) {
            return false;
        }
        if let Some((min, max)) = self.size {
            let size = volume.size(entry);
            if size < min || size > max {
                return false;
            }
        }
        self.extensions.is_empty() || {
            let name = volume.folded_name(entry);
            self.extensions.iter().any(|e| name.strip_suffix(e.as_slice()).is_some_and(|stem| stem.ends_with(b".")))
        }
    }
}

struct Word<'q> {
    text: &'q [u8],
    finder: Finder<'q>,
    similar: Option<(Similar, Vec<Needle>)>,
}

impl<'q> Word<'q> {
    fn new(text: &'q [u8]) -> Self {
        let similar = Similar::new(text).map(|similar| {
            let pieces = similar.pieces().iter().map(|p| Needle::new(p)).collect();
            (similar, pieces)
        });
        Self { text, finder: Finder::new(text), similar }
    }
}

/// A byte sequence to look for in the name table. It may include the separator before or after a
/// name to match only at its beginning or end.
struct Needle {
    finder: Finder<'static>,
    /// The parts of the name table worth reading; see [`skip`].
    rows: Vec<usize>,
    /// 1 if the sequence begins with the separator in front of the name.
    lead: usize,
}

impl Needle {
    fn new(sequence: &[u8]) -> Self {
        Self {
            finder: Finder::new(sequence).into_owned(),
            rows: skip::rows(sequence),
            lead: usize::from(sequence.first() == Some(&SEPARATOR)),
        }
    }

    /// Calls `visit` once for every entry of a slab whose name contains the sequence, with the
    /// position of its first occurrence.
    fn each(&self, volume: &VolumeIndex, slab: usize, mut visit: impl FnMut(EntryId, usize)) {
        let starts = &volume.table.name_start;
        for candidates in volume.skip.candidates(slab, &self.rows) {
            let last = candidates.end.min(volume.rows());
            let end = starts[last] as usize;
            let mut entry = candidates.start;
            while entry < last {
                let from = starts[entry] as usize - self.lead;
                let Some(offset) = self.finder.find(&volume.table.names[from..end]) else { break };
                let position = from + offset + self.lead;
                entry = volume.entry_at(position, entry);
                visit(entry as EntryId, position - starts[entry] as usize);
                entry += 1;
            }
        }
    }
}

struct Matcher<'q> {
    words: Vec<Word<'q>>,
    paths: &'q [PathPattern],
    filters: &'q Filters,
    /// Occurs in every match. If it is one of the words, its number comes with it: that word need
    /// not be searched for again.
    needle: Option<(Needle, Option<usize>)>,
    show_hidden: bool,
    rank: bool,
    now: u32,
}

impl<'q> Matcher<'q> {
    fn new(query: &'q Query, options: &Options) -> Self {
        let words: Vec<Word> = query.words.iter().map(|text| Word::new(text)).collect();
        // The longest candidate is a good guess at the rarest.
        let mut candidates: Vec<(Vec<u8>, Option<usize>)> = words.iter().enumerate().map(|(i, w)| (w.text.to_vec(), Some(i))).collect();
        let beginnings = query.paths.iter().filter(|p| !p.name_start.is_empty());
        candidates.extend(beginnings.map(|p| ([&[SEPARATOR], &p.name_start[..]].concat(), None)));
        if let [extension] = &query.filters.extensions[..] {
            candidates.push(([b".", &extension[..], &[SEPARATOR]].concat(), None));
        }
        let needle = candidates.into_iter().max_by_key(|(bytes, _)| bytes.len()).map(|(bytes, word)| (Needle::new(&bytes), word));
        Self {
            words,
            paths: &query.paths,
            filters: &query.filters,
            needle,
            show_hidden: options.show_hidden,
            rank: options.sort == Sort::Relevance,
            now: options.now,
        }
    }

    fn scan(&self, volume: &VolumeIndex, slab: usize, floor: &AtomicI32, found: &mut dyn FnMut(EntryId, i32)) {
        match &self.needle {
            Some((needle, word)) => needle.each(volume, slab, |entry, at| {
                if let Some(score) = self.rate(volume, entry, word.map(|word| (word, at)), floor.load(Relaxed)) {
                    found(entry, score);
                }
            }),
            None => {
                // Entry 0 is the root folder, which is never a result. Deleted entries need this
                // check only here: they have no name in which a needle could be found.
                for entry in (slab * SLAB).max(1)..((slab + 1) * SLAB).min(volume.rows()) {
                    let entry = entry as EntryId;
                    if !volume.is_gone(entry)
                        && let Some(score) = self.rate(volume, entry, None, floor.load(Relaxed))
                    {
                        found(entry, score);
                    }
                }
            }
        }
    }

    /// The conditions that do not involve words.
    fn admits(&self, volume: &VolumeIndex, entry: EntryId) -> bool {
        (self.show_hidden || !volume.is_hidden(entry)) && self.filters.accepts(volume, entry)
    }

    /// Scores an entry, or returns `None` if it does not match. `known` gives the first
    /// occurrence of one of the words when the caller has already found it. Scores that cannot
    /// reach `floor` are not worked out.
    fn rate(&self, volume: &VolumeIndex, entry: EntryId, known: Option<(usize, usize)>, floor: i32) -> Option<i32> {
        if !self.admits(volume, entry) {
            return None;
        }
        let name = Name::of(volume, entry);
        let terms = self.words.len() + self.paths.len();
        let mut points = 0;
        for (i, word) in self.words.iter().enumerate() {
            let first = match known {
                Some((known_word, position)) if known_word == i => position,
                _ => word.finder.find(name.folded)?,
            };
            if self.rank {
                // A single letter occurs in millions of names, mostly in the middle.
                if terms == 1 && first > 0 && 600 + coverage(word.text.len(), name.folded.len()) + BEST_STANDING < floor {
                    return Some(HOPELESS);
                }
                points += word_points(word, &name, first);
            }
        }
        if !self.paths.iter().all(|p| p.matches(volume, entry)) {
            return None;
        }
        if !self.rank {
            return Some(0);
        }
        points += self.paths.iter().map(|p| 750 + coverage(p.name_start.len(), name.folded.len())).sum::<i32>();
        let points = points / terms.max(1) as i32;
        Some(if points + BEST_STANDING < floor { HOPELESS } else { points + self.standing(volume, entry) })
    }

    /// The word whose pieces narrow down the names worth comparing: the longest one.
    fn guide(&self) -> Option<&Word<'q>> {
        self.words.iter().filter(|w| w.similar.is_some()).max_by_key(|w| w.text.len())
    }

    /// Finds names that match every word, at least one of them with a mistake.
    fn scan_similar(&self, guide: &Word, volume: &VolumeIndex, slab: usize, floor: &AtomicI32, found: &mut dyn FnMut(EntryId, i32)) {
        let pieces = guide.similar.iter().flat_map(|(_, pieces)| pieces);
        let first = slab * SLAB;
        // A name can contain several pieces but must be looked at once.
        let mut candidates = [0u64; SLAB / 64];
        for piece in pieces {
            piece.each(volume, slab, |entry, _| {
                let at = entry as usize - first;
                candidates[at / 64] |= 1 << (at % 64);
            });
        }
        for (i, mut bits) in candidates.into_iter().enumerate() {
            while bits != 0 {
                let entry = (first + i * 64 + bits.trailing_zeros() as usize) as EntryId;
                bits &= bits - 1;
                if let Some(score) = self.rate_similar(volume, entry, floor.load(Relaxed)) {
                    found(entry, score);
                }
            }
        }
    }

    fn rate_similar(&self, volume: &VolumeIndex, entry: EntryId, floor: i32) -> Option<i32> {
        /// Puts every similar name after every exact match.
        const BEHIND: i32 = 5_000;
        if !self.admits(volume, entry) {
            return None;
        }
        let name = Name::of(volume, entry);
        let (mut points, mut mistakes) = (0, 0);
        for word in &self.words {
            let errors = match &word.similar {
                Some((similar, _)) => similar.errors(name.folded)?,
                None => 0,
            };
            if errors == 0 {
                points += word_points(word, &name, word.finder.find(name.folded)?);
                continue;
            }
            let least = 400 - 150 * errors as i32 + coverage(word.text.len(), name.folded.len());
            if self.words.len() == 1 && self.paths.is_empty() && least + 250 + BEST_STANDING - BEHIND < floor {
                return Some(HOPELESS);
            }
            let (similar, _) = word.similar.as_ref()?;
            let at_word_start = (0..name.folded.len())
                .filter(|at| name.starts_word(*at))
                .any(|at| similar.errors_at_start(&name.folded[at..]) == Some(errors));
            points += least + 250 * at_word_start as i32;
            mistakes += errors;
        }
        if mistakes == 0 || !self.paths.iter().all(|p| p.matches(volume, entry)) {
            return None;
        }
        Some(points / self.words.len() as i32 + self.standing(volume, entry) - BEHIND)
    }

    /// What an entry earns regardless of the words typed: recent files rise, system internals
    /// and deeply buried files sink.
    fn standing(&self, volume: &VolumeIndex, entry: EntryId) -> i32 {
        let age = i64::from(self.now) - i64::from(volume.modified(entry));
        let recency = match age.div_euclid(86_400) {
            // The clock of another device can be a little ahead. Other dates in the future are wrong.
            -1..=0 => BEST_STANDING,
            1..7 => 90,
            7..30 => 60,
            30..180 => 30,
            180..365 => 15,
            _ => 0,
        };
        let place = volume.place(entry);
        recency - place.penalty as i32 - (place.depth as i32 * 4).min(60) - 40 * volume.is_hidden(entry) as i32
    }
}

impl PathPattern {
    fn matches(&self, volume: &VolumeIndex, entry: EntryId) -> bool {
        if !volume.folded_name(entry).starts_with(&self.name_start) {
            return false;
        }
        let mut folder = Some(volume.parent(entry));
        for (i, wanted) in self.folders.iter().enumerate().rev() {
            let Some(at) = folder else { return false };
            let actual = if at == ROOT { &volume.root_name } else { volume.folded_name(at) };
            let fits = if i == 0 && !self.whole_first { actual.ends_with(wanted) } else { actual == &wanted[..] };
            if !fits {
                return false;
            }
            folder = (at != ROOT).then(|| volume.parent(at));
        }
        true
    }
}

/// A name together with its capitals.
struct Name<'a> {
    folded: &'a [u8],
    volume: &'a VolumeIndex,
    start: usize,
}

impl<'a> Name<'a> {
    fn of(volume: &'a VolumeIndex, entry: EntryId) -> Self {
        Self { folded: volume.folded_name(entry), volume, start: volume.table.name_start[entry as usize] as usize }
    }

    /// Whether a word begins at `at`: after a space or punctuation, at a capital in `camelCase`,
    /// or where letters and digits meet.
    fn starts_word(&self, at: usize) -> bool {
        let Some(before) = at.checked_sub(1).map(|i| self.folded[i]) else { return true };
        let here = self.folded[at];
        let is_capital = |at: usize| self.volume.is_capital(self.start + at);
        match (before.is_ascii(), here.is_ascii()) {
            // Letters of other scripts take several bytes; only their first can begin a word.
            (true, false) => !before.is_ascii_alphanumeric(),
            (false, _) => here.is_ascii_digit(),
            (true, true) => {
                !before.is_ascii_alphanumeric()
                    || !here.is_ascii_alphanumeric()
                    || before.is_ascii_digit() != here.is_ascii_digit()
                    || (is_capital(at) && !is_capital(at - 1))
            }
        }
    }
}

/// How well a word fits a name that contains it, `first` being its first occurrence.
fn word_points(word: &Word, name: &Name, first: usize) -> i32 {
    let length = word.text.len();
    if first == 0 {
        match name.folded[length..].split_first() {
            None => return 1_000,
            Some((b'.', extension)) if !extension.contains(&b'.') => return 950,
            _ => {}
        }
    }
    let mut at = Some(first);
    while let Some(start) = at {
        if name.starts_word(start) {
            let whole = name.folded.get(start + length).is_none_or(|next| next.is_ascii() && !next.is_ascii_alphanumeric());
            return if start == 0 { 750 } else { 550 } + 50 * whole as i32 + coverage(length, name.folded.len());
        }
        at = word.finder.find(&name.folded[start + 1..]).map(|next| start + 1 + next);
    }
    300 + coverage(length, name.folded.len())
}

/// Up to 100 points for how much of the name was typed.
fn coverage(typed: usize, name: usize) -> i32 {
    (100 * typed / name.max(1)).min(100) as i32
}

struct Order<'a> {
    volumes: &'a [&'a VolumeIndex],
    sort: Sort,
    reverse: bool,
    keep: usize,
    /// A score that at least `keep` hits have reached, so that weaker ones need no closer look.
    /// Remains at the minimum unless the best scores come first.
    floor: AtomicI32,
}

impl Order<'_> {
    /// `Less` means `a` is listed before `b`. Ties are broken by position, so the order never
    /// depends on how the work was divided between threads.
    fn compare(&self, a: &Hit, b: &Hit) -> Ordering {
        let (va, vb) = (self.volumes[a.volume as usize], self.volumes[b.volume as usize]);
        let by_name = || va.folded_name(a.entry).cmp(vb.folded_name(b.entry));
        let order = match self.sort {
            Sort::Relevance => b.score.cmp(&a.score).then_with(|| vb.modified(b.entry).cmp(&va.modified(a.entry))),
            Sort::Name => by_name(),
            Sort::Size => vb.size(b.entry).cmp(&va.size(a.entry)),
            Sort::Modified => vb.modified(b.entry).cmp(&va.modified(a.entry)),
            Sort::Disk => a.volume.cmp(&b.volume).then_with(by_name),
        };
        let order = if self.reverse { order.reverse() } else { order };
        order.then_with(|| (a.volume, a.entry).cmp(&(b.volume, b.entry)))
    }
}

/// Counts hits and keeps the best `order.keep` of them.
struct Best<'a> {
    order: &'a Order<'a>,
    hits: Vec<Hit>,
    /// The last hit that still made the cut; anything after it can be ignored.
    worst: Option<Hit>,
    count: u64,
}

impl<'a> Best<'a> {
    fn new(order: &'a Order<'a>) -> Self {
        Self { order, hits: Vec::new(), worst: None, count: 0 }
    }

    fn push(&mut self, hit: Hit) {
        self.count += 1;
        if hit.score < self.order.floor.load(Relaxed) {
            return;
        }
        if let Some(worst) = &self.worst
            && self.order.compare(&hit, worst) == Ordering::Greater
        {
            return;
        }
        self.hits.push(hit);
        if self.hits.len() >= self.order.keep.saturating_mul(2).max(256) {
            self.trim();
        }
    }

    fn trim(&mut self) {
        let keep = self.order.keep;
        if keep == 0 {
            self.hits.clear();
        } else if self.hits.len() > keep {
            self.hits.select_nth_unstable_by(keep - 1, |a, b| self.order.compare(a, b));
            self.hits.truncate(keep);
            self.worst = self.hits.last().copied();
        }
        if self.order.sort == Sort::Relevance
            && !self.order.reverse
            && let Some(worst) = &self.worst
        {
            self.order.floor.fetch_max(worst.score, Relaxed);
        }
    }

    fn merge(mut self, other: Self) -> Self {
        self.count += other.count;
        self.hits.extend(other.hits);
        self.trim();
        self
    }

    fn into_page(mut self, offset: usize) -> Vec<Hit> {
        self.trim();
        self.hits.sort_unstable_by(|a, b| self.order.compare(a, b));
        self.hits.drain(..offset.min(self.hits.len()));
        self.hits
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::index::tests::{ROOT_KEY, dir, file, meta};
    use crate::index::{Builder, Skip, flag};
    use crate::synth::{self, Random};
    use crate::time::FixedZone;

    const NOW: u32 = 1_798_000_000;

    fn query(text: &str) -> Query {
        Query::parse(text, NOW as i64, &FixedZone(0))
    }

    fn names(catalog: &Catalog, text: &str, options: &Options) -> Vec<String> {
        catalog.search(&query(text), options).hits.iter().map(|h| name::display(&catalog.volume(h).name(h.entry)).into_owned()).collect()
    }

    fn sample() -> Catalog {
        let mut c = Builder::new(ROOT_KEY);
        let docs = dir(&mut c, 40, ROOT_KEY, "Documents", 0);
        let windows = dir(&mut c, 41, ROOT_KEY, "Windows", 0);
        let secret = dir(&mut c, 42, ROOT_KEY, "AppData", flag::HIDDEN);
        file(&mut c, docs, "report.pdf", 5_000, NOW - 400 * 86_400, 0);
        file(&mut c, docs, "Annual Report 2024.pdf", 9_000, NOW - 400 * 86_400, 0);
        file(&mut c, docs, "reporting guidelines.docx", 7_000, NOW - 400 * 86_400, 0);
        file(&mut c, docs, "unreported.txt", 1, NOW - 400 * 86_400, 0);
        file(&mut c, docs, "myReport.txt", 2, NOW - 400 * 86_400, 0);
        file(&mut c, windows, "report.dll", 200 << 20, NOW - 400 * 86_400, 0);
        file(&mut c, secret, "report.log", 3, NOW - 10, 0);
        file(&mut c, docs, "Отчёт за год.docx", 4_000, NOW - 5, 0);
        let mut d = Builder::new(ROOT_KEY);
        let music = dir(&mut d, 40, ROOT_KEY, "Music", 0);
        file(&mut d, music, "report theme.mp3", 8 << 20, NOW - 3 * 86_400, 0);
        file(&mut d, music, "holiday.mp3", 9 << 20, NOW - 2 * 86_400, 0);
        let mut d_meta = meta("D:\\");
        d_meta.label = "Media".into();
        Catalog { volumes: vec![c.finish(meta("C:\\"), Skip::default()).0, d.finish(d_meta, Skip::default()).0] }
    }

    fn options() -> Options {
        Options { now: NOW, ..Options::default() }
    }

    #[test]
    fn better_matches_come_first() {
        let got = names(&sample(), "report", &options());
        assert_eq!(got[0], "report.pdf", "{got:?}");
        assert!(got[1..4].iter().any(|n| n == "report.log"), "{got:?}");
        let rank = |name: &str| got.iter().position(|n| n == name).unwrap();
        assert!(rank("report theme.mp3") < rank("Annual Report 2024.pdf"));
        assert!(rank("Annual Report 2024.pdf") < rank("unreported.txt"));
        assert!(rank("myReport.txt") < rank("unreported.txt"));
        assert_eq!(got.len(), 8);
    }

    #[test]
    fn all_words_are_required_in_any_order() {
        assert_eq!(names(&sample(), "2024 report", &options()), ["Annual Report 2024.pdf"]);
        assert_eq!(names(&sample(), "\"report 2024\"", &options()), ["Annual Report 2024.pdf"]);
        assert!(names(&sample(), "\"2024 report\"", &Options { similar: false, ..options() }).is_empty());
    }

    #[test]
    fn letter_case_is_ignored_in_every_script() {
        let exact = Options { similar: false, ..options() };
        assert_eq!(names(&sample(), "ОТЧЁТ", &exact), ["Отчёт за год.docx"]);
        assert_eq!(names(&sample(), "MYREPORT", &exact), ["myReport.txt"]);
    }

    #[test]
    fn filters() {
        let c = sample();
        assert_eq!(names(&c, "ext:mp3", &options()), ["holiday.mp3", "report theme.mp3"]);
        assert_eq!(names(&c, "ext:mp3,dll report", &options()).len(), 2);
        assert_eq!(names(&c, "size:>100mb", &options()), ["report.dll"]);
        assert_eq!(names(&c, "disk:D report", &options()), ["report theme.mp3"]);
        assert_eq!(names(&c, "disk:media report", &options()), ["report theme.mp3"]);
        assert_eq!(names(&c, "modified:today", &options()), ["Отчёт за год.docx", "report.log"]);
        assert_eq!(names(&c, "disk:Z report", &options()).len(), 0);
        // An extension must be the whole last part of the name.
        assert!(names(&c, "ext:df", &options()).is_empty());
    }

    #[test]
    fn hidden_files_can_be_left_out() {
        let hide = Options { show_hidden: false, ..options() };
        let got = names(&sample(), "report", &hide);
        assert!(!got.contains(&"report.log".to_string()));
        assert_eq!(got.len(), 7);
    }

    #[test]
    fn path_patterns() {
        let c = sample();
        assert_eq!(names(&c, r"documents\rep", &options()).len(), 2);
        assert_eq!(names(&c, r"ments\rep", &options()).len(), 2);
        assert!(names(&c, r"\ments\rep", &options()).is_empty());
        assert_eq!(names(&c, r"C:\windows\", &options()), ["report.dll"]);
        assert_eq!(names(&c, r"d:\mus", &options()), ["Music"]);
        assert_eq!(names(&c, r"c:\", &options()).len(), 3);
        assert!(names(&c, r"x:\c:\documents\rep", &options()).is_empty());
    }

    #[test]
    fn similar_names_follow_exact_ones() {
        let c = sample();
        let got = c.search(&query("reprot"), &options());
        assert_eq!((got.total, got.similar), (0, 8));
        assert_eq!(names(&c, "holday", &options()), ["holiday.mp3"]);
        assert_eq!(names(&c, "отчет", &options()), ["Отчёт за год.docx"]);
        assert!(names(&c, "holday", &Options { similar: false, ..options() }).is_empty());
        let mixed = names(&c, "reports", &options());
        assert!(!mixed.is_empty());
    }

    #[test]
    fn sorting_and_paging() {
        let c = sample();
        let by = |sort, reverse| names(&c, "ext:pdf,mp3,dll", &Options { sort, reverse, ..options() });
        assert_eq!(by(Sort::Size, false)[..2], ["report.dll", "holiday.mp3"]);
        assert_eq!(by(Sort::Size, true)[0], "report.pdf");
        assert_eq!(by(Sort::Name, false)[..2], ["Annual Report 2024.pdf", "holiday.mp3"]);
        assert_eq!(by(Sort::Modified, false)[0], "holiday.mp3");
        assert_eq!(by(Sort::Disk, true)[0], "report theme.mp3");
        let all = by(Sort::Name, false);
        let page = names(&c, "ext:pdf,mp3,dll", &Options { sort: Sort::Name, offset: 2, limit: 2, ..options() });
        assert_eq!(page, all[2..4]);
        assert!(names(&c, "report", &Options { offset: 1000, ..options() }).is_empty());
        let counted = c.search(&query("report"), &Options { limit: 0, similar: false, ..options() });
        assert_eq!((counted.hits.len(), counted.total), (0, 8));
    }

    #[test]
    fn a_browse_list_contains_everything_once() {
        let c = Catalog { volumes: vec![synth::volume(40_000, 5), synth::volume(1_000, 6)] };
        for sort in [Sort::Name, Sort::Size, Sort::Modified, Sort::Disk] {
            let got = c.search(&Query::default(), &Options { sort, limit: usize::MAX, ..options() });
            assert_eq!(got.total, 41_000);
            let mut seen: Vec<_> = got.hits.iter().map(|h| (h.volume, h.entry)).collect();
            seen.sort_unstable();
            seen.dedup();
            assert_eq!(seen.len(), 41_000);
        }
    }

    #[test]
    fn nonsense_dates_are_not_recent() {
        let mut b = Builder::new(ROOT_KEY);
        file(&mut b, ROOT_KEY, "note without date.txt", 1, 0, 0);
        file(&mut b, ROOT_KEY, "note from the future.txt", 1, NOW + 400 * 86_400, 0);
        file(&mut b, ROOT_KEY, "note from last week.txt", 1, NOW - 8 * 86_400, 0);
        file(&mut b, ROOT_KEY, "note a minute ahead.txt", 1, NOW + 60, 0);
        let c = Catalog { volumes: vec![b.finish(meta("C:\\"), Skip::default()).0] };
        assert_eq!(names(&c, "note", &options())[..2], ["note a minute ahead.txt", "note from last week.txt"]);
        let by_date = names(&c, "", &Options { sort: Sort::Modified, ..options() });
        assert_eq!((by_date.len(), by_date[3].as_str()), (4, "note without date.txt"));
        assert_eq!(names(&c, "modified:<2026", &options()).len(), 0);
        assert_eq!(names(&c, "modified:>2020", &options()).len(), 3);
    }

    /// Checks the engine against the obvious implementation on random data and queries.
    #[test]
    fn agrees_with_a_simple_search() {
        let c = Catalog { volumes: vec![synth::volume(60_000, 1), synth::volume(20_000, 2)] };
        let mut random = Random::new(99);
        let mut nonempty = 0;
        for _ in 0..400 {
            // Take pieces of real names, so that most queries match something.
            let volume = &c.volumes[random.below(2)];
            let source = name::display(&volume.name(1 + random.below(volume.len() - 1) as u32)).into_owned();
            let chars: Vec<char> = source.chars().filter(|ch| !ch.is_whitespace()).collect();
            let from = random.below(chars.len());
            let length = 1 + random.below(6);
            let mut text: String = chars[from..].iter().take(length).collect();
            match random.below(6) {
                0 => text += " ext:pdf",
                1 => text += " size:>1mb",
                2 => text += " e",
                3 => text += " modified:30d",
                _ => {}
            }
            let q = query(&text);
            let show_hidden = random.below(2) == 0;
            let got = c.search(&q, &Options { limit: usize::MAX, similar: false, show_hidden, ..options() });
            let mut expected = Vec::new();
            for (v, volume) in c.volumes.iter().enumerate() {
                for e in 1..volume.len() as u32 {
                    let lower = String::from_utf8(volume.name(e)).unwrap().to_lowercase();
                    let words = q.words.iter().all(|w| lower.contains(std::str::from_utf8(w).unwrap()));
                    let file = !volume.is_dir(e);
                    let extension = q.filters.extensions.is_empty() || (file && lower.ends_with(".pdf"));
                    let size = q.filters.size.is_none() || (file && volume.size(e) > 1 << 20);
                    let recent = q.filters.modified.is_none() || volume.modified(e) >= NOW - 30 * 86_400;
                    if words && extension && size && recent && (show_hidden || !volume.is_hidden(e)) {
                        expected.push((v as u32, e));
                    }
                }
            }
            let mut found: Vec<_> = got.hits.iter().map(|h| (h.volume, h.entry)).collect();
            found.sort_unstable();
            assert_eq!(found, expected, "{text}");
            assert_eq!(got.total as usize, expected.len());
            nonempty += !expected.is_empty() as u32;
            // A short page is the beginning of the full list.
            let page = c.search(&q, &Options { limit: 7, similar: false, show_hidden, ..options() });
            assert_eq!(page.hits[..], got.hits[..got.hits.len().min(7)], "{text}");
            assert_eq!(page.total, got.total, "{text}");
            let reversed = c.search(&q, &Options { limit: 7, similar: false, reverse: true, show_hidden, ..options() });
            let last = got.hits.iter().rev().take(7);
            assert!(reversed.hits.iter().zip(last).all(|(a, b)| a.score == b.score), "{text}");
            assert_eq!(reversed.total, got.total, "{text}");
        }
        assert!(nonempty > 300, "{nonempty} queries matched something");
    }

    #[test]
    fn similar_search_agrees_with_checking_every_name() {
        let c = Catalog { volumes: vec![synth::volume(30_000, 4)] };
        for text in ["reprot", "invocie", "bugdet", "docunent", "договр", "projcet ivoice", "scren"] {
            let q = query(text);
            let got = c.search(&q, &Options { limit: usize::MAX, ..options() });
            if got.total >= ENOUGH {
                continue;
            }
            let volume = &c.volumes[0];
            let words: Vec<Similar> = q.words.iter().map(|w| Similar::new(w).unwrap()).collect();
            let expected = (1..volume.len() as u32).filter(|e| words.iter().all(|w| w.errors(volume.folded_name(*e)).is_some())).count();
            assert_eq!((got.total + got.similar) as usize, expected, "{text}");
            assert_eq!(got.hits.len(), expected, "{text}");
            // A short page is the beginning of the full list.
            let page = c.search(&q, &Options { limit: 15, ..options() });
            assert_eq!((page.total, page.similar), (got.total, got.similar), "{text}");
            assert_eq!(page.hits[..], got.hits[..got.hits.len().min(15)], "{text}");
        }
    }

    #[test]
    fn word_starts() {
        let starts = |text: &str| {
            let mut b = Builder::new(ROOT_KEY);
            file(&mut b, ROOT_KEY, text, 0, 0, 0);
            let index = b.finish(meta("C:\\"), Skip::default()).0;
            let name = Name::of(&index, 1);
            (0..text.len()).filter(|at| name.starts_word(*at)).collect::<Vec<_>>()
        };
        assert_eq!(starts("my_file v2"), [0, 2, 3, 7, 8, 9]);
        assert_eq!(starts("myFile"), [0, 2]);
        assert_eq!(starts("ab"), [0]);
        assert_eq!(starts("HTML page"), [0, 4, 5]);
        assert_eq!(starts("мой файл1"), [0, 7, 15]);
    }
}
