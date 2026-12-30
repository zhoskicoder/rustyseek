//! The search engine: a parallel pass over the name table.
//!
//! A query is reduced to one byte sequence that every match must contain. The map in [`skip`]
//! rules out most of the name table, vectorised substring search finds the sequence in the rest,
//! and only names that contain it are examined further.

use std::borrow::Borrow;
use std::cmp::Ordering;
use std::ops::Range;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering::Relaxed};
use std::time::Instant;

use memchr::memmem::Finder;
use rayon::prelude::*;

use crate::index::{EntryId, ROOT, VolumeIndex, name_at};
use crate::name::{self, SEPARATOR};
use crate::pattern;
use crate::plain::plain;
use crate::query::{Filters, Kind, PathPattern, Query};
use crate::similar::Similar;
use crate::skip::{self, SLAB};
use crate::visible::Visible;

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
    /// When to stop looking and return what has been found by then.
    pub deadline: Option<Instant>,
}

impl Default for Options {
    fn default() -> Self {
        Self { sort: Sort::Relevance, reverse: false, offset: 0, limit: 100, show_hidden: true, similar: true, now: 0, deadline: None }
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
    /// Best first, or in the order asked for. Similar names come after all exact matches.
    pub hits: Vec<Hit>,
    /// Entries that match exactly, including those beyond `limit`.
    pub total: u64,
    /// Entries that match only with a typing mistake. They follow all exact matches.
    pub similar: u64,
    /// The deadline came first, so there may be more.
    pub is_cut_short: bool,
}

/// Searches a part of a volume and reports each match with its score. The first function tells whether an
/// entry counts at all, and is asked before anything else.
type Scan<'a> = dyn Fn(&VolumeIndex, Part, &mut dyn FnMut(EntryId) -> bool, &mut dyn FnMut(EntryId, i32)) + Sync + 'a;

/// Ends a search that takes too long.
struct Clock {
    deadline: Option<Instant>,
    is_over: AtomicBool,
}

impl Clock {
    fn is_over(&self) -> bool {
        if !self.is_over.load(Relaxed) && self.deadline.is_some_and(|deadline| Instant::now() >= deadline) {
            self.is_over.store(true, Relaxed);
        }
        self.is_over.load(Relaxed)
    }
}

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
        self.search_as(query, options, None)
    }

    /// Finds and counts only what a user may see. `visible` has one element for each volume;
    /// without it, everything is found.
    pub fn search_as(&self, query: &Query, options: &Options, visible: Option<&[&Visible]>) -> Results {
        self.collect(query, options, visible, |_, best| best.into_sorted())
    }

    /// Everything a user may see that matches, in order and without regard to `offset` and `limit`.
    /// Meant for scrolling through millions of files, which would be slow page by page.
    pub fn list_as(&self, query: &Query, options: &Options, visible: Option<&[&Visible]>) -> Listing {
        let options = Options { offset: 0, limit: usize::MAX, ..options.clone() };
        let results = self.collect(query, &options, visible, |order, best| order.sort_all(best.hits));
        let Results { hits, total, similar, is_cut_short } = results;
        let rows = hits.into_iter().map(|hit| (hit.volume, hit.entry)).collect();
        Listing { rows, total, similar, is_cut_short, versions: self.volumes.iter().map(|volume| volume.borrow().rows_version()).collect() }
    }

    fn collect(
        &self,
        query: &Query,
        options: &Options,
        visible: Option<&[&Visible]>,
        sorted: impl Fn(&Order, Best) -> Vec<Hit>,
    ) -> Results {
        let volumes: Vec<&VolumeIndex> = self.volumes.iter().map(Borrow::borrow).collect();
        let shows = |v: u32, entry: EntryId| visible.is_none_or(|visible| visible[v as usize].shows(volumes[v as usize], entry));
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
        let jobs: Vec<(u32, Part)> = volumes
            .iter()
            .enumerate()
            .filter(|(_, volume)| query.filters.accepts_disk(volume))
            .flat_map(|(v, volume)| Part::all(volume).map(move |part| (v as u32, part)))
            .collect();
        let clock = Clock { deadline: options.deadline, is_over: AtomicBool::new(false) };
        let run = |scan: &Scan| {
            jobs.par_iter()
                .fold(
                    || Best::new(&order),
                    |mut best, (v, part)| {
                        let (mut looked, mut is_over) = (0u32, clock.is_over());
                        if is_over {
                            return best;
                        }
                        // How long a search takes must not depend on names that the user may not see.
                        let mut counts = |entry| {
                            looked += 1;
                            is_over |= looked.is_multiple_of(64) && clock.is_over();
                            !is_over && shows(*v, entry)
                        };
                        let mut found = |entry, score| best.push(Hit { volume: *v, entry, score });
                        scan(volumes[*v as usize], *part, &mut counts, &mut found);
                        best
                    },
                )
                .reduce(|| Best::new(&order), Best::merge)
        };

        let exact = run(&|volume, part, counts, found| matcher.scan(volume, part, &order.floor, counts, found));
        let (total, mut similar) = (exact.count, 0);
        let mut hits = sorted(&order, exact);
        if options.similar
            && total < ENOUGH
            && !clock.is_over()
            && let Some(guide) = matcher.guide()
        {
            let near = run(&|volume, part, counts, found| matcher.scan_similar(guide, volume, part, &order.floor, counts, found));
            similar = near.count;
            hits.extend(sorted(&order, near));
        }
        hits.truncate(order.keep);
        hits.drain(..options.offset.min(hits.len()));
        Results { hits, total, similar, is_cut_short: clock.is_over.into_inner() }
    }
}

/// A long list of results, from which pages can be taken at any place. It stays as it was while the
/// index changes: what has been deleted since then is missing, and what is new does not appear.
pub struct Listing {
    rows: Vec<(u32, EntryId)>,
    /// See [`Results::total`].
    pub total: u64,
    /// See [`Results::similar`].
    pub similar: u64,
    /// See [`Results::is_cut_short`].
    pub is_cut_short: bool,
    /// See [`VolumeIndex::rows_version`].
    versions: Vec<u64>,
}

/// A line of a list, to find it again in a later one.
pub struct Mark {
    row: (u32, EntryId),
    versions: Vec<u64>,
}

impl Listing {
    pub fn mark(&self, at: u64) -> Option<Mark> {
        let row = *self.rows.get(usize::try_from(at).ok()?)?;
        Some(Mark { row, versions: self.versions.clone() })
    }

    /// Where a line of an earlier list is in this one, if it is still there and that can be found out.
    pub fn find(&self, mark: &Mark) -> Option<u64> {
        let at = (self.versions == mark.versions).then(|| self.rows.par_iter().position_any(|row| *row == mark.row));
        at.flatten().map(|at| at as u64)
    }

    /// Files and folders in the list.
    pub fn len(&self) -> usize {
        self.rows.len()
    }

    pub fn is_empty(&self) -> bool {
        self.rows.is_empty()
    }

    /// Whether the numbers in the list still mean the same files in this catalog.
    pub fn is_of<V: Borrow<VolumeIndex>>(&self, catalog: &Catalog<V>) -> bool {
        self.versions.iter().copied().eq(catalog.volumes.iter().map(|volume| volume.borrow().rows_version()))
    }

    /// A part of the list. An entry that has been deleted since then is `None`. The catalog must be
    /// the one it was [made of](Self::is_of).
    pub fn page<V: Borrow<VolumeIndex>>(&self, catalog: &Catalog<V>, offset: usize, limit: usize) -> Vec<Option<Hit>> {
        let from = offset.min(self.rows.len());
        let rows = &self.rows[from..from.saturating_add(limit).min(self.rows.len())];
        let is_there = |volume: u32, entry| !catalog.volumes[volume as usize].borrow().is_gone(entry);
        rows.iter().map(|(volume, entry)| is_there(*volume, *entry).then_some(Hit { volume: *volume, entry: *entry, score: 0 })).collect()
    }
}

impl Filters {
    fn accepts_disk(&self, volume: &VolumeIndex) -> bool {
        let (label, root) = (&volume.meta.label, &volume.root_name);
        // Folding never changes the length.
        let is_label = |wanted: &[u8]| wanted.len() == label.len() && name::folded(label) == wanted;
        self.disks.is_empty()
            || self.disks.iter().any(|d| d == root || (root.len() == 2 && root[1] == b':' && d[..] == root[..1]) || is_label(d))
    }

    fn accepts(&self, volume: &VolumeIndex, entry: EntryId) -> bool {
        if let Some((from, to)) = self.modified {
            let modified = volume.modified(entry);
            if modified == 0 || modified < from || modified > to {
                return false;
            }
        }
        let is_dir = volume.is_dir(entry);
        if !self.kinds.is_empty() {
            let name = volume.folded_name(entry);
            let extension = memchr::memrchr(b'.', name).map_or(&[][..], |dot| &name[dot + 1..]);
            let is_of = |kind: &Kind| match kind {
                Kind::Folder => is_dir,
                Kind::File => !is_dir,
                Kind::Extension(all) => !is_dir && all.iter().any(|one| one.as_bytes() == extension),
            };
            if !self.kinds.iter().any(is_of) {
                return false;
            }
        }
        if self.size.is_none() && self.extensions.is_empty() {
            return true;
        }
        // Folders have neither a size nor an extension.
        if is_dir {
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

/// What one thread looks through at a time.
#[derive(Clone, Copy)]
enum Part {
    /// A slab of the name table. Names that are spelled differently without accents are passed over.
    Names(usize),
    /// As many of those, in their plain spelling.
    Plain(usize),
}

impl Part {
    fn all(volume: &VolumeIndex) -> impl Iterator<Item = Self> + use<> {
        let (names, plain) = (volume.rows().div_ceil(SLAB), volume.plain.len().div_ceil(SLAB));
        (0..names).map(Self::Names).chain((0..plain).map(Self::Plain))
    }

    /// Positions in the respective table.
    fn range(self, volume: &VolumeIndex) -> Range<usize> {
        let (part, len) = match self {
            Self::Names(slab) => (slab, volume.rows()),
            Self::Plain(part) => (part, volume.plain.len()),
        };
        part * SLAB..((part + 1) * SLAB).min(len)
    }

    /// The entry at a position, and its name as it is compared with what was typed. `None` if it has
    /// been deleted or belongs to the other table.
    fn at(self, volume: &VolumeIndex, at: usize) -> Option<(EntryId, Name<'_>)> {
        match self {
            Self::Names(_) => {
                let entry = at as EntryId;
                let start = volume.table.name_start[at] as usize;
                (!volume.plain.has(entry)).then(|| (entry, Name { text: volume.folded_name(entry), volume, start: Some(start) }))
            }
            Self::Plain(_) => {
                let (entry, text) = volume.plain.at(at);
                (!volume.is_gone(entry)).then_some((entry, Name { text, volume, start: None }))
            }
        }
    }
}

/// A word to look for, in its plain spelling.
struct Word {
    text: Vec<u8>,
    finder: Finder<'static>,
    /// As it was typed, if that was with accents.
    typed: Option<Finder<'static>>,
    similar: Option<(Similar, Vec<Needle>)>,
}

impl Word {
    fn new(typed: &[u8]) -> Self {
        let text = plain(typed).into_owned();
        let similar = Similar::new(&text).map(|similar| {
            let pieces = similar.pieces().iter().map(|p| Needle::new(p)).collect();
            (similar, pieces)
        });
        Self { finder: Finder::new(&text).into_owned(), typed: (text != typed).then(|| Finder::new(typed).into_owned()), text, similar }
    }

    /// Whether somebody typed accents that the name does not have.
    fn misses_accents(&self, name: &Name, entry: EntryId) -> bool {
        self.typed.as_ref().is_some_and(|typed| {
            let stored = name.volume.folded_name(entry);
            // Accents that are characters of their own begin with one of these bytes. No closer look
            // is taken at them.
            name.start.is_some() || typed.find(stored).is_none() && !stored.iter().any(|byte| matches!(byte, 0xCC | 0xCD))
        })
    }
}

/// A byte sequence to look for in a table of names. It may include the separator before or after a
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

    /// Calls `visit` once for every position in a part whose name contains the sequence, and with
    /// where in the name it is for the first time.
    fn each(&self, volume: &VolumeIndex, part: Part, mut visit: impl FnMut(usize, usize)) {
        match part {
            Part::Names(slab) => {
                for candidates in volume.skip.candidates(slab, &self.rows) {
                    let range = candidates.start..candidates.end.min(volume.rows());
                    self.each_in(&volume.table.names, &volume.table.name_start, range, &mut visit);
                }
            }
            Part::Plain(_) => self.each_in(&volume.plain.names, &volume.plain.starts, part.range(volume), &mut visit),
        }
    }

    fn each_in(&self, names: &[u8], starts: &[u32], range: Range<usize>, visit: &mut impl FnMut(usize, usize)) {
        let end = starts[range.end] as usize;
        let mut at = range.start;
        while at < range.end {
            let from = starts[at] as usize - self.lead;
            let Some(offset) = self.finder.find(&names[from..end]) else { break };
            let position = from + offset + self.lead;
            at = name_at(starts, position, at);
            visit(at, position - starts[at] as usize);
            at += 1;
        }
    }
}

struct Matcher<'q> {
    words: Vec<Word>,
    /// In their plain spelling, like the paths.
    patterns: Vec<Vec<u8>>,
    paths: Vec<PathPattern>,
    filters: &'q Filters,
    excluded: Vec<Matcher<'q>>,
    /// Occurs in every match. If it is one of the words, its number comes with it: that word need
    /// not be searched for again.
    needle: Option<(Needle, Option<usize>)>,
    show_hidden: bool,
    rank: bool,
    now: u32,
}

impl<'q> Matcher<'q> {
    fn new(query: &'q Query, options: &Options) -> Self {
        // Nothing is left of an accent without a letter.
        let words: Vec<Word> = query.words.iter().map(|text| Word::new(text)).filter(|word| !word.text.is_empty()).collect();
        let patterns: Vec<Vec<u8>> = query.patterns.iter().map(|p| plain(p).into_owned()).collect();
        let paths: Vec<PathPattern> = query.paths.iter().map(PathPattern::plain).collect();
        // The longest candidate is a good guess at the rarest.
        let mut candidates: Vec<(Vec<u8>, Option<usize>)> = words.iter().enumerate().map(|(i, w)| (w.text.clone(), Some(i))).collect();
        let pattern_needles = patterns.iter().map(|p| pattern::needle(p));
        let path_needles = paths.iter().map(|p| match pattern::has_placeholders(&p.name_start) {
            true => pattern::needle(&p.name_start),
            false if p.name_start.is_empty() => Vec::new(),
            false => [&[SEPARATOR], &p.name_start[..]].concat(),
        });
        candidates.extend(pattern_needles.chain(path_needles).filter(|needle| !needle.is_empty()).map(|needle| (needle, None)));
        if let [extension] = &query.filters.extensions[..]
            && extension.is_ascii()
        {
            candidates.push(([b".", &extension[..], &[SEPARATOR]].concat(), None));
        }
        let needle = candidates.into_iter().max_by_key(|(bytes, _)| bytes.len()).map(|(bytes, word)| (Needle::new(&bytes), word));
        Self {
            words,
            patterns,
            paths,
            filters: &query.filters,
            excluded: {
                let options = Options { sort: Sort::Name, show_hidden: true, ..options.clone() };
                query.excluded.iter().map(|excluded| Matcher::new(excluded, &options)).collect()
            },
            needle,
            show_hidden: options.show_hidden,
            rank: options.sort == Sort::Relevance,
            now: options.now,
        }
    }

    fn scan(
        &self,
        volume: &VolumeIndex,
        part: Part,
        floor: &AtomicI32,
        counts: &mut dyn FnMut(EntryId) -> bool,
        found: &mut dyn FnMut(EntryId, i32),
    ) {
        let mut look = |at: usize, known: Option<(usize, usize)>| {
            if let Some((entry, name)) = part.at(volume, at)
                && counts(entry)
                && let Some(score) = self.rate(volume, entry, &name, known, floor.load(Relaxed))
            {
                found(entry, score);
            }
        };
        match &self.needle {
            Some((needle, word)) => needle.each(volume, part, |at, position| look(at, word.map(|word| (word, position)))),
            None => {
                for at in part.range(volume) {
                    // The root folder is never a result. Deleted entries need this check only here:
                    // they have no name in which a needle could be found.
                    let is_result = matches!(part, Part::Plain(_)) || at != ROOT as usize && !volume.is_gone(at as EntryId);
                    if is_result {
                        look(at, None);
                    }
                }
            }
        }
    }

    /// The conditions that do not involve words and paths.
    fn admits(&self, volume: &VolumeIndex, entry: EntryId, name: &Name) -> bool {
        let is_excluded = |other: &Matcher| other.filters.accepts_disk(volume) && other.rate(volume, entry, name, None, i32::MIN).is_some();
        (self.show_hidden || !volume.is_hidden(entry))
            && self.filters.accepts(volume, entry)
            && self.patterns.iter().all(|p| pattern::fits(p, name.text))
            && !self.excluded.iter().any(is_excluded)
    }

    /// Scores an entry, or returns `None` if it does not match. `known` gives the first
    /// occurrence of one of the words when the caller has already found it. Scores that cannot
    /// reach `floor` are not worked out.
    fn rate(&self, volume: &VolumeIndex, entry: EntryId, name: &Name, known: Option<(usize, usize)>, floor: i32) -> Option<i32> {
        /// What it costs if somebody typed accents that a name does not have. Not much less than the
        /// difference between the beginning of a name and the middle.
        const WITHOUT_ACCENTS: i32 = 150;
        if !self.admits(volume, entry, name) {
            return None;
        }
        let terms = self.words.len() + self.paths.len();
        let mut points = 0;
        for (i, word) in self.words.iter().enumerate() {
            let first = match known {
                Some((known_word, position)) if known_word == i => position,
                _ => word.finder.find(name.text)?,
            };
            if self.rank {
                // A single letter occurs in millions of names, mostly in the middle.
                if terms == 1 && first > 0 && 600 + coverage(word.text.len(), name.text.len()) + BEST_STANDING < floor {
                    return Some(HOPELESS);
                }
                points += word_points(word, name, first) - WITHOUT_ACCENTS * word.misses_accents(name, entry) as i32;
            }
        }
        if !self.paths.iter().all(|p| p.matches(volume, entry, name)) {
            return None;
        }
        if !self.rank {
            return Some(0);
        }
        points += self.paths.iter().map(|p| 750 + coverage(p.name_start.len(), name.text.len())).sum::<i32>();
        let points = points / terms.max(1) as i32;
        Some(if points + BEST_STANDING < floor { HOPELESS } else { points + self.standing(volume, entry, points == EXACT) })
    }

    /// The word whose pieces narrow down the names worth comparing: the longest one.
    fn guide(&self) -> Option<&Word> {
        self.words.iter().filter(|w| w.similar.is_some()).max_by_key(|w| w.text.len())
    }

    /// Finds names that match every word, at least one of them with a mistake.
    fn scan_similar(
        &self,
        guide: &Word,
        volume: &VolumeIndex,
        part: Part,
        floor: &AtomicI32,
        counts: &mut dyn FnMut(EntryId) -> bool,
        found: &mut dyn FnMut(EntryId, i32),
    ) {
        let pieces = guide.similar.iter().flat_map(|(_, pieces)| pieces);
        let first = part.range(volume).start;
        // A name can contain several pieces but must be looked at once.
        let mut candidates = [0u64; SLAB / 64];
        for piece in pieces {
            piece.each(volume, part, |at, _| candidates[(at - first) / 64] |= 1 << ((at - first) % 64));
        }
        for (i, mut bits) in candidates.into_iter().enumerate() {
            while bits != 0 {
                let at = first + i * 64 + bits.trailing_zeros() as usize;
                bits &= bits - 1;
                if let Some((entry, name)) = part.at(volume, at)
                    && counts(entry)
                    && let Some(score) = self.rate_similar(volume, entry, &name, floor.load(Relaxed))
                {
                    found(entry, score);
                }
            }
        }
    }

    fn rate_similar(&self, volume: &VolumeIndex, entry: EntryId, name: &Name, floor: i32) -> Option<i32> {
        /// Puts every similar name after every exact match.
        const BEHIND: i32 = 5_000;
        if !self.admits(volume, entry, name) {
            return None;
        }
        let (mut points, mut mistakes) = (0, 0);
        for word in &self.words {
            let errors = match &word.similar {
                Some((similar, _)) => similar.errors(name.text)?,
                None => 0,
            };
            if errors == 0 {
                points += word_points(word, name, word.finder.find(name.text)?);
                continue;
            }
            let least = 400 - 150 * errors as i32 + coverage(word.text.len(), name.text.len());
            if self.words.len() == 1 && self.paths.is_empty() && least + 250 + BEST_STANDING - BEHIND < floor {
                return Some(HOPELESS);
            }
            let (similar, _) = word.similar.as_ref()?;
            let at_word_start =
                (0..name.text.len()).filter(|at| name.starts_word(*at)).any(|at| similar.errors_at_start(&name.text[at..]) == Some(errors));
            points += least + 250 * at_word_start as i32;
            mistakes += errors;
        }
        if mistakes == 0 || !self.paths.iter().all(|p| p.matches(volume, entry, name)) {
            return None;
        }
        Some(points / self.words.len() as i32 + self.standing(volume, entry, false) - BEHIND)
    }

    /// What an entry earns regardless of the words typed: recent files rise, while hidden ones, system
    /// internals and deeply buried files sink. Whoever types a whole name knows that it is hidden.
    fn standing(&self, volume: &VolumeIndex, entry: EntryId, is_exact: bool) -> i32 {
        /// So much that a new file in a hidden folder for temporary files comes after a new document that has the
        /// word in the middle of its name.
        const HIDDEN: i32 = 120;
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
        recency - place.penalty as i32 - (place.depth as i32 * 4).min(60) - HIDDEN * (!is_exact && volume.is_hidden(entry)) as i32
    }
}

impl PathPattern {
    /// The same without accents.
    fn plain(&self) -> Self {
        Self {
            folders: self.folders.iter().map(|folder| plain(folder).into_owned()).collect(),
            name_start: plain(&self.name_start).into_owned(),
            whole_first: self.whole_first,
        }
    }

    fn matches(&self, volume: &VolumeIndex, entry: EntryId, name: &Name) -> bool {
        let fits = if pattern::has_placeholders(&self.name_start) {
            pattern::fits(&self.name_start, name.text)
        } else {
            name.text.starts_with(&self.name_start)
        };
        if !fits {
            return false;
        }
        // From the inside out. A drive can be in a folder of another one, and then its root has several parts.
        let mut at = volume.parent(entry);
        let mut root = volume.root_name.rsplit(|byte| *byte == b'\\');
        let mut around = || match at {
            ROOT => root.next().map(plain),
            folder => {
                at = volume.parent(folder);
                Some(volume.plain_name(folder).into())
            }
        };
        self.folders.iter().enumerate().rev().all(|(i, wanted)| {
            around().is_some_and(|actual| {
                if pattern::has_placeholders(wanted) {
                    pattern::fits(wanted, &actual)
                } else if i == 0 && !self.whole_first {
                    actual.ends_with(wanted)
                } else {
                    *actual == wanted[..]
                }
            })
        })
    }
}

/// A name as it is compared with what was typed.
struct Name<'a> {
    /// In lower case and without accents.
    text: &'a [u8],
    volume: &'a VolumeIndex,
    /// Where it is in the name table, unless it is spelled differently there.
    start: Option<usize>,
}

impl Name<'_> {
    /// Whether a word begins at `at`: after a space or punctuation, at a capital in `camelCase`,
    /// or where letters and digits meet.
    fn starts_word(&self, at: usize) -> bool {
        let Some(before) = at.checked_sub(1).map(|i| self.text[i]) else { return true };
        let here = self.text[at];
        let is_capital = |at: usize| self.start.is_some_and(|start| self.volume.is_capital(start + at));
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

/// The points for a word that is the whole name.
const EXACT: i32 = 1_000;

/// How well a word fits a name that contains it, `first` being its first occurrence.
fn word_points(word: &Word, name: &Name, first: usize) -> i32 {
    let length = word.text.len();
    if first == 0 {
        match name.text[length..].split_first() {
            None => return EXACT,
            Some((b'.', extension)) if !extension.contains(&b'.') => return 950,
            _ => {}
        }
    }
    let mut at = Some(first);
    while let Some(start) = at {
        if name.starts_word(start) {
            let whole = name.text.get(start + length).is_none_or(|next| next.is_ascii() && !next.is_ascii_alphanumeric());
            return if start == 0 { 750 } else { 550 } + 50 * whole as i32 + coverage(length, name.text.len());
        }
        at = word.finder.find(&name.text[start + 1..]).map(|next| start + 1 + next);
    }
    300 + coverage(length, name.text.len())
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

    /// The same order, on all cores and with most comparisons between numbers side by side in memory.
    /// Looking up millions of names again and again would take seconds.
    fn sort_all(&self, hits: Vec<Hit>) -> Vec<Hit> {
        let beginning = |hit: &Hit, skip: usize| {
            let name = self.volumes[hit.volume as usize].folded_name(hit.entry);
            let mut first = [0; 8];
            first[skip..].iter_mut().zip(name).for_each(|(to, from)| *to = *from);
            u64::from_be_bytes(first)
        };
        let key = |hit: &Hit| {
            let volume = self.volumes[hit.volume as usize];
            let key = match self.sort {
                Sort::Relevance => !(u64::from(hit.score.cast_unsigned() ^ 1 << 31) << 32 | u64::from(volume.modified(hit.entry))),
                Sort::Name => beginning(hit, 0),
                Sort::Size => !volume.size(hit.entry),
                Sort::Modified => !u64::from(volume.modified(hit.entry)),
                Sort::Disk => u64::from(hit.volume) << 48 | beginning(hit, 2),
            };
            if self.reverse { !key } else { key }
        };
        let mut keyed: Vec<(u64, Hit)> = hits.into_par_iter().map(|hit| (key(&hit), hit)).collect();
        keyed.par_sort_unstable_by(|(a, hit_a), (b, hit_b)| a.cmp(b).then_with(|| self.compare(hit_a, hit_b)));
        keyed.into_iter().map(|(_, hit)| hit).collect()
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

    fn into_sorted(mut self) -> Vec<Hit> {
        self.trim();
        self.hits.sort_unstable_by(|a, b| self.order.compare(a, b));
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
    fn a_search_ends_when_its_time_is_over() {
        let catalog = Catalog { volumes: vec![crate::synth::volume(20_000, 1)] };
        let query = Query::parse("report", 0, &FixedZone(0));
        let search = |deadline| catalog.search(&query, &Options { deadline, ..options() });
        let all = search(None);
        assert!(all.total > 100 && !all.is_cut_short);
        assert_eq!(search(Some(Instant::now() + std::time::Duration::from_secs(60))), all);
        let none = search(Some(Instant::now()));
        assert_eq!((none.total, none.similar, none.is_cut_short), (0, 0, true));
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
    fn hidden_files_come_after_others() {
        let mut c = Builder::new(ROOT_KEY);
        let docs = dir(&mut c, 40, ROOT_KEY, "Documents", 0);
        let hidden = dir(&mut c, 41, ROOT_KEY, "AppData", flag::HIDDEN);
        let temporary = dir(&mut c, 42, hidden, "Temp", 0);
        file(&mut c, temporary, "report cache.tmp", 77, NOW - 5, 0);
        file(&mut c, docs, "Annual report.pdf", 5_000, NOW - 7_200, 0);
        file(&mut c, docs, "desktop.ini", 5, NOW - 5, flag::HIDDEN | flag::SYSTEM);
        file(&mut c, docs, "Desktop picture.jpg", 5_000, NOW - 5, 0);
        file(&mut c, docs, "AppData backup.zip", 5_000, NOW - 5, 0);
        let c = Catalog { volumes: vec![c.finish(meta("C:\\"), Skip::default()).0] };
        assert_eq!(names(&c, "report", &options()), ["Annual report.pdf", "report cache.tmp"]);
        assert_eq!(names(&c, "desk", &options()), ["Desktop picture.jpg", "desktop.ini"]);
        // Whoever knows its name finds it at once.
        assert_eq!(names(&c, "appdata", &options()), ["AppData", "AppData backup.zip"]);
        assert_eq!(names(&c, "desktop.ini", &options()), ["desktop.ini"]);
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
    fn similar_names_follow_exact_ones_in_every_order() {
        let mut b = Builder::new(ROOT_KEY);
        for (i, name) in ["reprot a", "a report", "z report", "reporu", "m report", "b repor"].into_iter().enumerate() {
            file(&mut b, ROOT_KEY, name, i as u64, NOW - 90_000 * i as u32, 0);
        }
        let c = Catalog { volumes: vec![b.finish(meta("C:\\"), Skip::default()).0] };
        for sort in [Sort::Relevance, Sort::Name, Sort::Size, Sort::Modified, Sort::Disk] {
            for reverse in [false, true] {
                let options = Options { sort, reverse, ..options() };
                let all = names(&c, "report", &options);
                assert_eq!(all.len(), 6);
                assert!(all.iter().enumerate().all(|(i, name)| name.contains("report") == (i < 3)), "{sort:?}, {reverse}: {all:?}");
                for offset in 0..6 {
                    let page = names(&c, "report", &Options { offset, limit: 2, ..options.clone() });
                    assert_eq!(page, all[offset..(offset + 2).min(6)], "{sort:?}, {reverse}, {offset}");
                }
            }
        }
    }

    #[test]
    fn placeholders_stand_for_the_rest_of_the_name() {
        let c = sample();
        // Without a word to rank by, the newest come first.
        assert_eq!(names(&c, "*.MP3", &options()), ["holiday.mp3", "report theme.mp3"]);
        assert_eq!(names(&c, "rep*.???", &options()).len(), 4);
        assert_eq!(names(&c, "report.???", &options()).len(), 3);
        assert_eq!(names(&c, "*2024* annual", &options()), ["Annual Report 2024.pdf"]);
        assert_eq!(names(&c, "отчёт*.docx", &options()), ["Отчёт за год.docx"]);
        assert_eq!(names(&c, r"doc*\*.pdf", &options()).len(), 2);
        assert_eq!(names(&c, r"ments\*.pdf", &options()).len(), 2);
        assert_eq!(names(&c, r"?:\*", &options()).len(), 4);
        assert_eq!(names(&c, "*", &options()).len(), c.len());
        assert!(names(&c, "*.pd", &options()).is_empty());
    }

    #[test]
    fn kinds() {
        let c = sample();
        assert_eq!(names(&c, "kind:folder", &Options { sort: Sort::Name, ..options() }), ["AppData", "Documents", "Music", "Windows"]);
        assert_eq!(names(&c, "kind:file", &options()).len(), 8 + 2);
        assert_eq!(
            names(&c, "kind:music,folder m", &Options { sort: Sort::Name, ..options() }),
            ["Documents", "holiday.mp3", "Music", "report theme.mp3"]
        );
        // Both must be the case, unlike two extensions or two kinds.
        assert_eq!(names(&c, "kind:document ext:pdf", &options()).len(), 2);
        assert!(names(&c, "kind:folder size:<1tb", &options()).is_empty());
    }

    #[test]
    fn some_can_be_left_out() {
        let c = sample();
        let left_out = |text: &str| {
            let (all, rest) = (names(&c, "report", &options()), names(&c, &format!("report {text}"), &options()));
            all.into_iter().filter(|name| !rest.contains(name)).collect::<Vec<_>>()
        };
        assert_eq!(left_out("!annual"), ["Annual Report 2024.pdf"]);
        assert_eq!(left_out("!\"report 2024\""), ["Annual Report 2024.pdf"]);
        assert_eq!(left_out("!ext:dll,log !*theme*"), ["report theme.mp3", "report.log", "report.dll"]);
        assert_eq!(left_out("!disk:media"), ["report theme.mp3"]);
        assert_eq!(left_out("!d:"), ["report theme.mp3"]);
        assert_eq!(left_out("!d:report !d:annual"), ["report theme.mp3"]);
        assert_eq!(left_out(r"!windows\"), ["report.dll"]);
        assert_eq!(left_out("! !size:"), [""; 0]);
        assert_eq!(names(&c, "!report !kind:folder", &options()), ["Отчёт за год.docx", "holiday.mp3"]);
        // Also among similar names.
        assert_eq!(names(&c, "reprot", &options()).len() - 1, names(&c, "reprot !annual", &options()).len());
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
    fn a_long_list_has_the_same_order_as_a_search() {
        let mut c = Catalog { volumes: vec![synth::volume(30_000, 7), synth::volume(9_000, 8)] };
        for text in ["", "report", "e", "ext:pdf", "invioce"] {
            for sort in [Sort::Relevance, Sort::Name, Sort::Size, Sort::Modified, Sort::Disk] {
                for reverse in [false, true] {
                    let options = Options { sort, reverse, limit: usize::MAX, ..options() };
                    let wanted = c.search(&query(text), &options);
                    let list = c.list_as(&query(text), &options, None);
                    assert_eq!((list.total, list.similar, list.len()), (wanted.total, wanted.similar, wanted.hits.len()));
                    let place = |hit: &Hit| (hit.volume, hit.entry);
                    let page: Vec<_> = list.page(&c, 0, usize::MAX).iter().map(|hit| place(&hit.unwrap())).collect();
                    assert_eq!(page, wanted.hits.iter().map(place).collect::<Vec<_>>(), "{text} {sort:?} {reverse}");
                }
            }
        }
        let list = c.list_as(&Query::default(), &options(), None);
        assert_eq!((list.page(&c, 38_990, 100).len(), list.page(&c, 50_000, 10).len()), (10, 0));
        let gone = list.page(&c, 0, 1)[0].unwrap();
        let volume = &mut c.volumes[gone.volume as usize];
        volume.track(crate::Track::Names);
        volume.edit().remove(gone.entry);
        assert!(list.is_of(&c) && list.page(&c, 0, 1)[0].is_none());
        c.volumes[gone.volume as usize].compact();
        assert!(!list.is_of(&c));
    }

    #[test]
    fn nobody_learns_of_files_they_may_not_see() {
        let c = Catalog { volumes: vec![synth::volume(30_000, 9), synth::volume(5_000, 10)] };
        let mut random = Random::new(3);
        let visible: Vec<Visible> = c
            .volumes
            .iter()
            .map(|volume| {
                let mut visible = Visible::default();
                visible.update(volume, |dir| dir == 0 || random.below(6) > 0);
                visible
            })
            .collect();
        let visible: Vec<&Visible> = visible.iter().collect();
        let may_see = |hit: &Hit| visible[hit.volume as usize].shows(c.volume(hit), hit.entry);
        let mut left_out = 0;
        for text in ["", "report", "e", "a", "ext:pdf", "invioce", "kind:folder", "!e", "amd64"] {
            for sort in [Sort::Relevance, Sort::Name, Sort::Size] {
                let all = Options { sort, limit: usize::MAX, similar: false, ..options() };
                let mut wanted = c.search(&query(text), &all).hits;
                let before = wanted.len();
                wanted.retain(may_see);
                left_out += before - wanted.len();
                let got = c.search_as(&query(text), &all, Some(&visible));
                assert_eq!((got.total as usize, &got.hits), (wanted.len(), &wanted), "{text}");
                // Better results that are left out must not push others off the page.
                let page = c.search_as(&query(text), &Options { limit: 20, ..all.clone() }, Some(&visible));
                assert_eq!((page.total, &page.hits[..]), (got.total, &wanted[..wanted.len().min(20)]), "{text}");
                let similar = c.search_as(&query(text), &Options { similar: true, ..all.clone() }, Some(&visible));
                assert!(similar.hits.iter().all(may_see));
                assert_eq!(c.list_as(&query(text), &all, Some(&visible)).total, got.total);
            }
        }
        assert!(left_out > 10_000);
        let nothing = [Visible::default(), Visible::default()];
        assert_eq!(c.search_as(&Query::default(), &options(), Some(&nothing.each_ref())), Results::default());
    }

    #[test]
    fn the_folders_of_users_are_as_near_as_a_drive() {
        let mut b = Builder::new(ROOT_KEY);
        let mut folder = |number, parent, name| dir(&mut b, number, parent, name, 0);
        let sam = [(10, "Users"), (11, "Sam"), (12, "Documents")].into_iter().fold(ROOT_KEY, |at, (number, name)| folder(number, at, name));
        let tools = [(20, "Tools"), (21, "Users"), (22, "Old")].into_iter().fold(ROOT_KEY, |at, (number, name)| folder(number, at, name));
        file(&mut b, tools, "plan of tools.txt", 1, NOW - 9 * 86_400, 0);
        file(&mut b, sam, "plan of Sam.txt", 1, NOW - 20 * 86_400, 0);
        let c = Catalog { volumes: vec![b.finish(meta("C:\\"), Skip::default()).0] };
        assert_eq!(names(&c, "plan", &options())[0], "plan of Sam.txt");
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
            match random.below(12) {
                0 => text += " ext:pdf",
                1 => text += " size:>1mb",
                2 => text += " e",
                3 => text += " modified:30d",
                4 => text += " !a",
                5 => text += " !ext:pdf",
                6 => text += " !*e?a*",
                7 => text = format!("*{text}*"),
                8 => text = format!("{}*", chars[..from.min(6)].iter().collect::<String>()),
                9 => text += " kind:document",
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
                    let has_letters = |pattern: &[u8]| {
                        let pattern: Vec<char> = std::str::from_utf8(pattern).unwrap().chars().collect();
                        crate::pattern::reference(&pattern, &lower.chars().collect::<Vec<_>>())
                    };
                    let patterns = q.patterns.iter().all(|pattern| has_letters(pattern));
                    let kind = q.filters.kinds.is_empty()
                        || file && [".pdf", ".docx", ".xlsx", ".txt", ".pptx", ".md", ".csv"].iter().any(|e| lower.ends_with(e));
                    let excluded = q.excluded.iter().any(|other| {
                        other.words.iter().any(|w| lower.contains(std::str::from_utf8(w).unwrap()))
                            || other.patterns.iter().any(|pattern| has_letters(pattern))
                            || !other.filters.extensions.is_empty() && file && lower.ends_with(".pdf")
                    });
                    if words && extension && size && recent && patterns && kind && !excluded && (show_hidden || !volume.is_hidden(e)) {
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
            let (_, name) = Part::Names(0).at(&index, 1).unwrap();
            (0..text.len()).filter(|at| name.starts_word(*at)).collect::<Vec<_>>()
        };
        assert_eq!(starts("my_file v2"), [0, 2, 3, 7, 8, 9]);
        assert_eq!(starts("myFile"), [0, 2]);
        assert_eq!(starts("ab"), [0]);
        assert_eq!(starts("HTML page"), [0, 4, 5]);
        assert_eq!(starts("мой файл1"), [0, 7, 15]);
    }

    #[test]
    fn similar_names_do_not_push_exact_ones_off_the_page() {
        let mut b = Builder::new(ROOT_KEY);
        (0..3).for_each(|i| file(&mut b, ROOT_KEY, &format!("anna {i}.jpg"), 1, NOW - 90 * 86_400, 0));
        (0..500).for_each(|i| file(&mut b, ROOT_KEY, &format!("manager {i}.dll"), 1, NOW - i, 0));
        let c = Catalog { volumes: vec![b.finish(meta("C:\\"), Skip::default()).0] };
        let page = Options { sort: Sort::Modified, limit: 20, ..options() };
        assert_eq!(c.search(&query("anna"), &page).total, 3);
        let got = names(&c, "anna", &page);
        assert!(got.iter().any(|name| name.contains("anna")), "{got:?}");
    }

    #[test]
    fn paths_on_a_volume_that_appears_in_a_folder() {
        let mut b = Builder::new(ROOT_KEY);
        let photos = dir(&mut b, 40, ROOT_KEY, "Photos", 0);
        file(&mut b, photos, "beach.jpg", 1, 1, 0);
        let c = Catalog { volumes: vec![b.finish(meta(r"C:\Mount\Data\"), Skip::default()).0] };
        assert_eq!(names(&c, r"data\photos\be", &options()), ["beach.jpg"]);
        // The path as it is shown.
        assert_eq!(name::display(&c.volumes[0].path(2)), r"C:\Mount\Data\Photos\beach.jpg");
        assert_eq!(names(&c, r"C:\Mount\Data\Photos\beach.jpg", &options()), ["beach.jpg"]);
    }

    /// One file with this name, and whether typing this finds it.
    fn finds(name: &str, typed: &str) -> bool {
        let mut b = Builder::new(ROOT_KEY);
        file(&mut b, ROOT_KEY, name, 1, 1, 0);
        let c = Catalog { volumes: vec![b.finish(meta("C:\\"), Skip::default()).0] };
        names(&c, typed, &Options { similar: false, ..options() }).len() == 1
    }

    /// NTFS keeps these letters apart, but whoever compares text by the rules of Windows for
    /// languages, ignoring capitals, finds one in the other.
    #[test]
    fn a_greek_word_ends_in_another_letter_than_its_capitals() {
        assert!(finds("ΟΔΟΣ.txt", "οδοσ") && finds("οδος.txt", "οδος"));
        assert!(finds("ΟΔΟΣ.txt", "οδος"), "the name is in capitals");
        assert!(finds("οδος.txt", "ΟΔΟΣ"), "the text is in capitals");
    }

    #[test]
    fn the_turkish_capital_with_a_dot() {
        assert!(finds("İstanbul.jpg", "İstanbul"));
        assert!(finds("İstanbul.jpg", "istanbul"));
    }

    /// Names from a Mac have accents as characters of their own.
    #[test]
    fn combining_accents() {
        assert!(finds("re\u{301}sume\u{301}.pdf", "re\u{301}sume\u{301}"));
        assert!(finds("re\u{301}sume\u{301}.pdf", "résumé"));
    }

    #[test]
    fn accents_need_not_be_typed() {
        assert!(finds("Отчёт.docx", "отчет") && finds("Отчет.docx", "отчёт"));
        assert!(finds("Łódź 2024.jpg", "lodz") && finds("Straße.pdf", "strasse") && finds("strasse.pdf", "STRAẞE"));
        assert!(finds("résumé final.pdf", "\"*sume f*.pdf\"") && finds("resume.pdf", "r?sum?.pdf") && finds("re\u{301}sume.pdf", "r?s*"));
        assert!(finds("İ.txt", "i ext:txt") && !finds("résumé.pdf", "!resume") && !finds("resume.pdf", "!résumé"));
        assert!(finds("mein.größe", "ext:größe") && finds("größe.ini", r"C:\grosse"));
        // й is another letter than и.
        assert!(finds("мой.txt", "мой") && finds("мои\u{306}.txt", "мой") && !finds("мой.txt", "мои") && !finds("мои.txt", "мой"));
        // Nothing is left to look for, so it is as if nothing had been typed.
        assert!(finds("a", "\u{301}") && finds("\u{301}", "\u{301}"));
    }

    #[test]
    fn folders_with_accents() {
        let mut b = Builder::new(ROOT_KEY);
        let jose = dir(&mut b, 40, ROOT_KEY, "José", 0);
        let vacation = dir(&mut b, 41, jose, "Été 2024", 0);
        file(&mut b, vacation, "plage.jpg", 1, 1, 0);
        let c = Catalog { volumes: vec![b.finish(meta(r"C:\Données\"), Skip::default()).0] };
        for text in [r"jose\ete 2024\pl", r"José\Été 2024\plage", r"\été*\", r"C:\donnees\jose\ete 2024\p", r"C:\Données\José\ete*\p*"]
        {
            assert_eq!(names(&c, &format!("\"{text}\""), &options()), ["plage.jpg"], "{text}");
        }
        assert_eq!(names(&c, r"josé\", &options()), ["Été 2024"]);
    }

    #[test]
    fn accents_that_were_typed_count() {
        let mut b = Builder::new(ROOT_KEY);
        for (name, age) in [("cote.txt", 0), ("Coté.txt", 100), ("côté.txt", 400), ("co\u{302}te\u{301}.txt", 500)] {
            file(&mut b, ROOT_KEY, name, 1, NOW - age * 86_400, 0);
        }
        let c = Catalog { volumes: vec![b.finish(meta("C:\\"), Skip::default()).0] };
        assert_eq!(names(&c, "cote", &options()), ["cote.txt", "Coté.txt", "côté.txt", "co\u{302}te\u{301}.txt"]);
        assert_eq!(names(&c, "CÔTÉ", &options()), ["côté.txt", "co\u{302}te\u{301}.txt", "cote.txt", "Coté.txt"]);
        // Every name once, even if another spelling of it is similar as well.
        let all = c.search(&query("cotes"), &options());
        assert_eq!((all.total, all.similar, all.hits.len()), (0, 4, 4));
    }

    #[test]
    fn names_with_accents_that_change() {
        let mut b = Builder::new(ROOT_KEY);
        let folder = dir(&mut b, 40, ROOT_KEY, "Été", 0);
        file(&mut b, folder, "café.txt", 1, 1, 0);
        file(&mut b, folder, "plain.txt", 1, 1, 0);
        let mut index = b.finish(meta("C:\\"), Skip::default()).0;
        index.track(crate::Track::Names);
        let mut c = Catalog { volumes: vec![index] };
        let change = |c: &mut Catalog, change: &dyn Fn(&mut crate::Editor)| change(&mut c.volumes[0].edit());
        let found = |c: &Catalog, text: &str| {
            let all = c.search(&query(text), &Options { similar: false, sort: Sort::Name, ..options() });
            assert_eq!(all.total as usize, all.hits.len());
            all.hits.iter().map(|hit| name::display(&c.volume(hit).path(hit.entry))[3..].to_string()).collect::<Vec<_>>()
        };
        let of = |editor: &crate::Editor, name: &str| editor.entries().find(|entry| editor.name(*entry) == name.as_bytes()).unwrap();
        assert_eq!(found(&c, "cafe"), [r"Été\café.txt"]);
        change(&mut c, &|editor| assert!(editor.relocate(of(editor, "café.txt"), 0, "thé.txt".as_bytes()).is_ok()));
        assert_eq!((found(&c, "cafe").len(), found(&c, "the")), (0, vec!["thé.txt".to_string()]));
        change(&mut c, &|editor| assert!(editor.relocate(of(editor, "plain.txt"), 0, "plaîn.txt".as_bytes()).is_ok()));
        change(&mut c, &|editor| assert!(editor.relocate(of(editor, "thé.txt"), 0, b"the.txt").is_ok()));
        assert_eq!(found(&c, "*.txt"), ["plaîn.txt", "the.txt"]);
        change(&mut c, &|editor| editor.remove(of(editor, "plaîn.txt")));
        change(&mut c, &|editor| editor.remove(of(editor, "Été")));
        assert_eq!((found(&c, "plain").len(), found(&c, "ete").len(), found(&c, "")), (0, 0, vec!["the.txt".to_string()]));
        c.volumes[0].compact();
        assert_eq!((c.volumes[0].plain.len(), found(&c, "*")), (0, vec!["the.txt".to_string()]));
    }

    /// In the name table a null separates names, so it must not reach the search. It cannot be typed
    /// into a console, but it can come from a file or another program: `rsk shell < file`.
    #[test]
    fn a_null_in_the_text_does_no_harm() {
        let mut b = Builder::new(ROOT_KEY);
        ["report", "a", "b", "report.pdf"].iter().for_each(|name| file(&mut b, ROOT_KEY, name, 1, 1, 0));
        let c = Catalog { volumes: vec![b.finish(meta("C:\\"), Skip::default()).0] };
        let panics = |text: &&str| {
            let search = || names(&c, text, &Options { similar: false, ..options() });
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(search)).is_err()
        };
        let wrong: Vec<&str> = ["\0", "a\0b", "report\0", "\0report"].into_iter().filter(panics).collect();
        assert!(wrong.is_empty(), "these end the program: {wrong:?}");
    }
}
