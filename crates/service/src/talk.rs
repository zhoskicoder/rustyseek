//! Answers the questions of one program.

use std::time::{Duration, Instant};

use rustyseek_core::{Catalog, Hit, Listing, Options, Query, Sort, VolumeIndex};
use rustyseek_indexer::unix_now;
use rustyseek_win::{Token, WindowsZone};
use rustyseek_wire::{Drive, Found, Item, LONGEST_REPLY, Order, Reply, Request, Search, VERSION};

use crate::viewer::{Files, Permits, RealPermits, Viewer};

/// The most results in one answer.
const MOST: u32 = 1_000;
/// Longer questions are cut off. Every name is shorter than this.
const LONGEST_TEXT: usize = 2_000;
/// How many other keyboard layouts are tried.
const MOST_OTHERS: usize = 3;
/// Changes to the index have to wait for a search. Even with many millions of files, it is over long before this,
/// unless somebody makes it difficult on purpose.
const LONGEST_SEARCH: Duration = Duration::from_secs(2);
/// How long the numbers of files that a user may see are good enough.
const COUNT_AGAIN: Duration = Duration::from_secs(5);

/// The drives, and what is known about them.
pub trait Source: Files {
    /// Without regard to who is asking: [`Drive::entries`] is only right while there is no index.
    fn drives(&self) -> Vec<Drive>;
    /// Grows whenever something happens.
    fn changes(&self) -> u64;
    /// How to find out what this user may see.
    fn permits(&self, user: Token) -> Box<dyn Permits> {
        Box::new(RealPermits(user))
    }
}

/// How much the user may see of each drive.
struct Counts {
    /// The name of a drive, its files and folders, and what could not be read there.
    drives: Vec<(String, u64, u32)>,
    /// When this was counted, and at which state.
    at: Instant,
    changes: u64,
}

/// One program that is connected.
pub struct Talk<P> {
    viewer: Viewer<P>,
    /// The last list that was asked for, and its number.
    list: Option<Listing>,
    number: u32,
    counts: Option<Counts>,
    has_greeted: bool,
}

fn options(search: &Search) -> Options {
    let sort = match search.order {
        Order::Best => Sort::Relevance,
        Order::Name => Sort::Name,
        Order::Size => Sort::Size,
        Order::Date => Sort::Modified,
        Order::Disk => Sort::Disk,
    };
    let Search { reverse, show_hidden, .. } = *search;
    Options { sort, reverse, show_hidden, limit: search.limit.min(MOST) as usize, now: unix_now() as u32, ..Options::default() }
}

/// What the text means, and after that what the same keys mean in other keyboard layouts.
fn queries(search: &Search) -> Vec<Query> {
    let texts = std::iter::once(&search.text).chain(search.others.iter().take(MOST_OTHERS));
    let parse = |text: &String| Query::parse(&text.chars().take(LONGEST_TEXT).collect::<String>(), unix_now(), &WindowsZone);
    texts.map(parse).collect()
}

/// The answer to the first query that finds something, and which one that is. If none does, the answer to the
/// first of them, which may contain similar names.
fn first_success<T>(queries: &[Query], options: &Options, find: impl Fn(&Query, &Options) -> T, total: impl Fn(&T) -> u64) -> (T, usize) {
    let as_typed = find(&queries[0], options);
    if total(&as_typed) > 0 {
        return (as_typed, 0);
    }
    // What is only similar to something that nobody has typed would be confusing.
    let exact = Options { similar: false, ..options.clone() };
    let others = queries.iter().enumerate().skip(1).filter(|(_, query)| !query.is_empty());
    let mut answers = others.map(|(at, query)| (find(query, &exact), at));
    answers.find(|(answer, _)| total(answer) > 0).unwrap_or((as_typed, 0))
}

/// How many bytes a path may have so that this many of them fit into an answer. For up to a hundred, that is as
/// long as paths in Windows can be.
fn longest_path(count: usize) -> usize {
    (LONGEST_REPLY / 2 / count.max(1)).min(usize::from(u16::MAX))
}

fn item(catalog: &Catalog<&VolumeIndex>, hit: &Hit, longest_path: usize) -> Item {
    let (volume, name) = (catalog.volume(hit), catalog.volume(hit).name(hit.entry));
    // Folders can be so deep inside each other that a path has millions of characters. No program can open that.
    let shortened = || [volume.meta.mount.as_bytes(), "…\\".as_bytes(), &name].concat();
    let path = volume.path_within(hit.entry, longest_path).unwrap_or_else(shortened);
    Item {
        name: (path.len() - name.len()) as u16,
        path,
        size: volume.size(hit.entry),
        modified: volume.modified(hit.entry),
        is_folder: volume.is_dir(hit.entry),
        is_hidden: volume.is_hidden(hit.entry),
    }
}

/// Adds what somebody should know about a search.
fn with_notes(mut found: Found, started: Instant, mut notes: Vec<String>, is_cut_short: bool) -> Found {
    if is_cut_short {
        notes.push("the search took too long, so there may be more".into());
    }
    (found.micros, found.notes) = (started.elapsed().as_micros() as u32, notes);
    found
}

impl<P: Permits> Talk<P> {
    pub fn new(permits: P) -> Self {
        Self { viewer: Viewer::new(permits), list: None, number: 0, counts: None, has_greeted: false }
    }

    /// For somebody who has just come back and is about to type. See [`VolumeIndex::wake`].
    pub fn wake(&self, source: &dyn Source) {
        source.with(&mut |catalog| catalog.volumes.iter().for_each(|volume| volume.wake()));
    }

    /// Finds out what the user may see, so that their first search need not wait for that.
    pub fn prepare(&mut self, source: &dyn Source) {
        self.viewer.with(source, |_, _| ());
    }

    pub fn answer(&mut self, request: Request, source: &dyn Source) -> Reply {
        match request {
            Request::Hello { version } => {
                self.has_greeted = version == VERSION;
                Reply::Hello { version: VERSION }
            }
            _ if !self.has_greeted => Reply::Refused("the window and the service are of different versions".into()),
            Request::Search(search) => {
                let (started, mut queries, options) = (Instant::now(), queries(&search), options(&search));
                let (found, reading, is_cut_short) = self.viewer.with(source, |catalog, visible| {
                    let options = Options { deadline: Some(Instant::now() + LONGEST_SEARCH), ..options };
                    let find = |query: &Query, options: &Options| catalog.search_as(query, options, Some(visible));
                    let (results, reading) = first_success(&queries, &options, find, |results| results.total);
                    let longest = longest_path(options.limit);
                    let items = results.hits.iter().map(|hit| item(catalog, hit, longest)).collect();
                    let found = Found { reading: reading as u8, total: results.total, similar: results.similar, items, ..Found::default() };
                    (found, reading, results.is_cut_short)
                });
                Reply::Found(with_notes(found, started, queries.swap_remove(reading).notes, is_cut_short))
            }
            Request::List { search, before } => {
                let (started, mut queries, options) = (Instant::now(), queries(&search), options(&search));
                let marks = before.filter(|(list, _)| *list == self.number).zip(self.list.as_ref());
                let marks = marks.map(|((_, lines), list)| lines.map(|line| list.mark(line))).unwrap_or_default();
                // There should not be two at once, because one can take many megabytes.
                self.list = None;
                let (list, offset, found, lines, reading) = self.viewer.with(source, |catalog, visible| {
                    let options = Options { deadline: Some(Instant::now() + LONGEST_SEARCH), ..options };
                    let find = |query: &Query, options: &Options| catalog.list_as(query, options, Some(visible));
                    let (list, reading) = first_success(&queries, &options, find, |list| list.total);
                    let lines = marks.each_ref().map(|mark| list.find(mark.as_ref()?));
                    let (mut offset, mut count) = (0, options.limit);
                    if let Some((_, [_, top])) = before {
                        let last = (list.total + list.similar).saturating_sub(1);
                        offset = lines[1].unwrap_or(top).min(last) / count.max(1) as u64 * count as u64;
                        // The screen may reach into the next page.
                        count *= 2;
                    }
                    let longest = longest_path(count);
                    let page = list.page(catalog, offset as usize, count);
                    let items = page.iter().flatten().map(|hit| item(catalog, hit, longest)).collect();
                    let found = Found { reading: reading as u8, total: list.total, similar: list.similar, items, ..Found::default() };
                    (list, offset, found, lines, reading)
                });
                let found = with_notes(found, started, queries.swap_remove(reading).notes, list.is_cut_short);
                self.list = Some(list);
                self.number = self.number.wrapping_add(1);
                Reply::Listed { list: self.number, offset, found, lines }
            }
            Request::Page { list, offset, limit } => {
                let Some(listing) = self.list.as_ref().filter(|_| list == self.number) else { return Reply::Outdated { list } };
                let items = self.viewer.with(source, |catalog, visible| {
                    listing.is_of(catalog).then(|| {
                        let limit = limit.min(MOST) as usize;
                        let page = listing.page(catalog, usize::try_from(offset).unwrap_or(usize::MAX), limit);
                        let longest = longest_path(limit);
                        // It may have been moved to where the user must not look.
                        let is_visible = |hit: &Hit| visible[hit.volume as usize].shows(catalog.volume(hit), hit.entry);
                        page.into_iter().map(|hit| hit.filter(is_visible).map(|hit| item(catalog, &hit, longest))).collect()
                    })
                });
                items.map_or(Reply::Outdated { list }, |items| Reply::Page { list, offset, items })
            }
            Request::Forget => {
                self.list = None;
                Reply::Done
            }
            Request::Status => self.status(source),
            Request::Unreadable { mount } => Reply::Unreadable(self.unreadable(source, Some(&mount))),
        }
    }

    fn status(&mut self, source: &dyn Source) -> Reply {
        self.viewer.renew(source);
        let changes = source.changes().wrapping_add(self.viewer.changes());
        if !self.counts.as_ref().is_some_and(|counts| counts.changes == changes || counts.at.elapsed() < COUNT_AGAIN) {
            self.counts = Some(Counts { drives: self.count(source), at: Instant::now(), changes });
        }
        let counts = self.counts.as_ref().map_or(&[][..], |counts| &counts.drives);
        let mut drives = source.drives();
        drives.retain(|drive| self.viewer.sees(&drive.mount));
        for drive in &mut drives {
            drive.unreadable = 0;
            if let Some((_, entries, unreadable)) = counts.iter().find(|(mount, ..)| *mount == drive.mount) {
                (drive.entries, drive.unreadable) = (*entries, *unreadable);
            }
        }
        Reply::Status { changes, drives }
    }

    fn count(&mut self, source: &dyn Source) -> Vec<(String, u64, u32)> {
        let options = Options { sort: Sort::Name, limit: 0, similar: false, ..Options::default() };
        let counts: Vec<(String, u64, bool)> = self.viewer.with(source, |catalog, visible| {
            let of = |(index, visible): (&&VolumeIndex, _)| {
                let one = Catalog { volumes: vec![*index] };
                let entries = one.search_as(&Query::default(), &options, Some(&[visible])).total;
                (index.meta.mount.clone(), entries, !index.meta.unreadable.is_empty())
            };
            catalog.volumes.iter().zip(visible.iter().copied()).map(of).collect()
        });
        let unreadable = |mount: &str, any: bool| if any { self.unreadable(source, Some(mount)).len() as u32 } else { 0 };
        counts.into_iter().map(|(mount, entries, any)| (mount.clone(), entries, unreadable(&mount, any))).collect()
    }

    /// What could not be read, as far as the user may know that it exists.
    fn unreadable(&self, source: &dyn Source, mount: Option<&str>) -> Vec<(String, String)> {
        /// Nobody reads more than that.
        const MOST: usize = 500;
        let mut all = Vec::new();
        source.with(&mut |catalog| {
            for index in catalog.volumes.iter().filter(|index| mount.is_none_or(|mount| index.meta.mount == mount)) {
                all.extend(index.meta.unreadable.iter().take(MOST).map(|item| (item.path.clone(), item.reason.clone())));
            }
        });
        all.retain(|(path, _)| self.viewer.may_see(path));
        all
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::made_up::MadeUp;
    use rustyseek_core::{DirId, name};
    use std::collections::HashMap;

    /// Everything is open.
    struct Open;
    impl Permits for Open {
        fn by_id(&self, _: &str, ids: &HashMap<u32, Vec<u32>>) -> HashMap<u32, Option<bool>> {
            ids.keys().map(|id| (*id, Some(true))).collect()
        }
        fn by_record(&self, _: &str, folders: &[(DirId, u32)]) -> HashMap<DirId, Option<bool>> {
            folders.iter().map(|(dir, _)| (*dir, Some(true))).collect()
        }

        fn by_path(&self, folders: &[(DirId, Vec<u8>)]) -> HashMap<DirId, Option<bool>> {
            folders.iter().map(|(dir, _)| (*dir, Some(true))).collect()
        }
    }

    fn talk(source: &MadeUp) -> Talk<Open> {
        let mut talk = Talk::new(Open);
        assert!(matches!(talk.answer(Request::Status, source), Reply::Refused(_)), "nobody has said hello");
        assert_eq!(talk.answer(Request::Hello { version: VERSION }, source), Reply::Hello { version: VERSION });
        talk
    }

    #[test]
    fn questions_are_answered() {
        let source = MadeUp::new(20_000);
        let mut talk = talk(&source);
        let search = Search { text: "report size:".into(), limit: 50, show_hidden: true, ..Search::default() };
        let Reply::Found(found) = talk.answer(Request::Search(search.clone()), &source) else { panic!() };
        assert!(found.items.len() == 50 && found.total > 50 && found.notes.len() == 1);
        for item in &found.items {
            let name = name::display(&item.path[item.name as usize..]).to_lowercase();
            assert!(name.contains("report") && !name.contains('\\') && item.path.starts_with(b"S:\\"), "{name}");
        }
        let Reply::Status { drives, .. } = talk.answer(Request::Status, &source) else { panic!() };
        assert_eq!((drives.len(), drives[0].entries), (1, 20_000));
        assert_eq!(talk.answer(Request::Unreadable { mount: "S:\\".into() }, &source), Reply::Unreadable(Vec::new()));
        // Too much is not a problem.
        let greedy = Search { text: "e".repeat(50_000), limit: u32::MAX, ..Search::default() };
        assert!(matches!(talk.answer(Request::Search(greedy), &source), Reply::Found(found) if found.total == 0));
        let all = Search { limit: u32::MAX, ..Search::default() };
        assert!(matches!(talk.answer(Request::Search(all), &source), Reply::Found(found) if found.items.len() == 1_000));
    }

    /// Whoever may create folders can put thousands of them into each other, and then a single path has
    /// millions of characters.
    #[test]
    fn folders_can_be_very_deep() {
        use rustyseek_core::index::Key;
        use rustyseek_core::{Builder, NewEntry, Skip, Source, VolumeMeta, flag};
        for file_system in ["NTFS", "ReFS"] {
            let mut around = Key { number: 5, sequence: 5 };
            let mut builder = Builder::new(around);
            let name = "deep".repeat(50);
            for number in 100..20_100 {
                let key = Key { number, sequence: 1 };
                let new = NewEntry { name: name.as_bytes(), parent: around, key, size: 0, modified: 0, flags: flag::DIR, security: 300 };
                builder.push(new).unwrap();
                around = key;
            }
            let key = Key { number: 99, sequence: 1 };
            builder.push(NewEntry { name: b"last.txt", parent: around, key, size: 0, modified: 0, flags: 0, security: 0 }).unwrap();
            let source = MadeUp(vec![builder.finish(VolumeMeta::new("S:\\", "S:\\", file_system, Source::Folders, 0), Skip::default()).0]);
            let mut talk = talk(&source);
            for (limit, longest) in [(1_000, 8_400), (50, 65_535)] {
                let search = Search { text: "deep".into(), limit, show_hidden: true, ..Search::default() };
                let reply = talk.answer(Request::Search(search), &source);
                assert!(reply.encode().len() < LONGEST_REPLY);
                let Reply::Found(found) = reply else { panic!() };
                assert_eq!((found.items.len(), found.total), (limit as usize, 20_000));
                assert!(found.items.iter().all(|item| item.path.len() <= longest && item.path[item.name as usize..] == *name.as_bytes()));
            }
            let last = Search { text: "last".into(), limit: 9, show_hidden: true, ..Search::default() };
            let Reply::Found(found) = talk.answer(Request::Search(last), &source) else { panic!() };
            assert_eq!(name::display(&found.items[0].path), "S:\\…\\last.txt");
            assert_eq!(found.items[0].path[found.items[0].name as usize..], *b"last.txt");
        }
    }

    #[test]
    fn a_forgotten_keyboard_layout_does_not_matter() {
        let source = MadeUp::new(20_000);
        let mut talk = talk(&source);
        let mut ask = |text: &str, others: &[&str]| {
            let others = others.iter().map(ToString::to_string).collect();
            let search = Search { text: text.into(), others, limit: 50, show_hidden: true, ..Search::default() };
            let Reply::Found(found) = talk.answer(Request::Search(search.clone()), &source) else { panic!() };
            let Reply::Listed { found: all, .. } = talk.answer(Request::List { search, before: None }, &source) else { panic!() };
            assert_eq!((all.reading, all.total, all.similar), (found.reading, found.total, found.similar));
            (found.reading, found.total, found.similar)
        };
        let (_, reports, _) = ask("report", &[]);
        assert!(reports > 50);
        assert_eq!(ask("кузщке", &["report"]), (1, reports, 0));
        assert_eq!(ask("кузщке", &["", "ext:", "zzqx", "report"]), (0, 0, 0), "not more than three");
        assert_eq!(ask("кузщке", &["zzqx", "report"]), (2, reports, 0));
        // What was typed comes first, even if only a little was found.
        assert_eq!(ask("report", &["e"]), (0, reports, 0));
        // Similar names count only for what was typed.
        let (reading, total, similar) = ask("repoqt", &["reqort"]);
        assert!(reading == 0 && total == 0 && similar > 0);
    }

    #[test]
    fn a_long_list_can_be_scrolled() {
        let source = MadeUp::new(20_000);
        let mut talk = talk(&source);
        let search = Search { order: Order::Name, limit: 100, show_hidden: true, ..Search::default() };
        let all = Request::List { search: search.clone(), before: None };
        let Reply::Listed { list, offset: 0, found, lines } = talk.answer(all, &source) else { panic!() };
        assert_eq!((found.items.len(), found.total, lines), (100, 20_000, [None; 2]));
        let mut page = |offset, limit| match talk.answer(Request::Page { list, offset, limit }, &source) {
            Reply::Page { items, .. } => items,
            other => panic!("{other:?}"),
        };
        assert_eq!(page(0, 100).into_iter().map(Option::unwrap).collect::<Vec<_>>(), found.items);
        assert_eq!((page(19_990, 100).len(), page(u64::MAX, 100).len()), (10, 0));
        // In another order, the same files are elsewhere.
        let [wanted, _] = [page(7_000, 1), page(u64::MAX, 1)];
        let again =
            |before, reverse| Request::List { search: Search { reverse, ..search.clone() }, before: Some((before, [7_000, 90_000])) };
        let Reply::Listed { list, offset, found: again_found, lines: [Some(at), None] } = talk.answer(again(list, true), &source) else {
            panic!()
        };
        // The line at the top does not exist, so it is the end of the list.
        assert_eq!((offset, again_found.items.len()), (19_900, 100));
        assert_eq!(talk.answer(Request::Page { list, offset: at, limit: 1 }, &source), Reply::Page { list, offset: at, items: wanted });
        // The number belongs to a list that is gone.
        assert!(matches!(talk.answer(again(list - 1, true), &source), Reply::Listed { lines: [None, None], .. }));
        // Whoever has scrolled gets what is on the screen, and enough after it.
        let request = Request::List { search: search.clone(), before: Some((0, [0, 7_199])) };
        let Reply::Listed { offset: 7_100, found, .. } = talk.answer(request, &source) else { panic!() };
        let Reply::Page { items, .. } = talk.answer(Request::Page { list: list + 2, offset: 7_100, limit: 200 }, &source) else { panic!() };
        assert_eq!(items.into_iter().map(Option::unwrap).collect::<Vec<_>>(), found.items);
        let list = list + 2;
        assert_eq!(talk.answer(Request::Page { list: list + 1, offset: 0, limit: 1 }, &source), Reply::Outdated { list: list + 1 });
        assert_eq!(talk.answer(Request::Forget, &source), Reply::Done);
        assert_eq!(talk.answer(Request::Page { list, offset: 0, limit: 1 }, &source), Reply::Outdated { list });
    }

    #[test]
    fn another_version_is_not_served() {
        let source = MadeUp::new(100);
        let mut talk = Talk::new(Open);
        assert_eq!(talk.answer(Request::Hello { version: VERSION + 1 }, &source), Reply::Hello { version: VERSION });
        assert!(matches!(talk.answer(Request::Search(Search::default()), &source), Reply::Refused(_)));
    }
}
