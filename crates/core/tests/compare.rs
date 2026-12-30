//! Compares the search with a slow and simple one that shares no code with it, on names, queries and
//! options that the tests inside the crate leave out: other scripts, very short names, paths,
//! phrases, several filters at once, changed and reloaded indexes, all orders, pages and typing
//! mistakes. The simple search works from what the query was made of, not from how it was parsed.

use std::ops::Range;

use rayon::prelude::*;
use rustyseek_core::index::Key;
use rustyseek_core::synth::Random;
use rustyseek_core::time::FixedZone;
use rustyseek_core::{
    Builder, Catalog, Facts, Hit, NewEntry, Options, Query, Skip, Sort, Source, Track, VolumeIndex, VolumeMeta, flag, name, store,
};

const NOW: u32 = 1_798_000_000;
const DAY: u32 = 86_400;
/// Three hours east of UTC.
const EAST: i64 = 3 * 3600;
const ROOT: Key = Key { number: 5, sequence: 5 };

const PARTS: &[&str] = &[
    "a",
    "b",
    "e",
    "ab",
    "re",
    "report",
    "Report",
    "REPORT",
    "rep",
    "docs",
    "Docs",
    "annual",
    "Invoice",
    "I",
    "i",
    "İ",
    "ı",
    "ß",
    "ẞ",
    "ss",
    "Σ",
    "σ",
    "Ж",
    "ж",
    "Й",
    "й",
    "и\u{306}",
    "отчёт",
    "ОТЧЁТ",
    "é",
    "É",
    "e\u{301}",
    "中",
    "文件",
    "报告",
    "🎉",
    "\u{212A}",
    "ǅ",
    "ﬁ",
    " ",
    " ",
    "_",
    "-",
    ".",
    "1",
    "22",
    "2024",
];
const EXTENSIONS: &[&str] = &["pdf", "PDF", "txt", "docx", "gz", "tar.gz", "отч", "c", "h"];

fn file_name(random: &mut Random) -> Vec<u8> {
    let mut text = String::new();
    let parts = if random.below(40) == 0 { 60 } else { 1 + random.below(5) };
    (0..parts).for_each(|_| text += random.pick(PARTS));
    if random.below(2) == 0 {
        text = format!("{text}.{}", random.pick(EXTENSIONS));
    }
    let mut bytes = text.into_bytes();
    if random.below(30) == 0 {
        // Half of a character that takes two units.
        name::push_utf16(&mut bytes, [0xD800 + random.below(0x800) as u16]);
        bytes.extend(random.pick(PARTS).bytes());
    }
    bytes
}

fn facts(random: &mut Random, is_dir: bool) -> Facts {
    let hidden = if random.below(12) == 0 { flag::HIDDEN } else { 0 };
    let system = if random.below(12) == 0 { flag::SYSTEM } else { 0 };
    let size = match random.below(4) {
        _ if is_dir => 0,
        0 => random.below(3) as u64,
        1 => (1 << 20) - 1 + random.below(3) as u64,
        2 => u64::from(u32::MAX) - 1 + random.below(3) as u64,
        _ => random.number() >> (24 + random.below(40)),
    };
    let modified = match random.below(6) {
        0 => 0,
        1 => NOW - NOW % DAY - EAST as u32 + random.below(3) as u32 - 1,
        2 => NOW + random.below(900 * DAY as usize) as u32,
        _ => NOW - random.below(900 * DAY as usize) as u32,
    };
    Facts { size, modified, flags: hidden | system | if is_dir { flag::DIR } else { 0 }, security: 0 }
}

fn volume(random: &mut Random, entries: usize, mount: &str, label: &str) -> VolumeIndex {
    let mut builder = Builder::new(ROOT);
    let mut folders = vec![ROOT];
    for i in 0..entries {
        let is_dir = random.below(5) == 0;
        let key = Key { number: 100 + i as u32, sequence: 1 };
        let parent = folders[random.below(folders.len().min(300))];
        let (name, facts) = (file_name(random), facts(random, is_dir));
        let Facts { size, modified, flags, security } = facts;
        builder.push(NewEntry { name: &name, parent, key, size, modified, flags, security }).unwrap();
        if is_dir {
            folders.push(key);
        }
    }
    let meta = VolumeMeta { label: label.into(), ..VolumeMeta::new(mount, mount, "NTFS", Source::Mft, 0) };
    builder.finish(meta, Skip::default()).0
}

/// Adds, renames, moves, hides and removes a good part of what is there.
fn change(random: &mut Random, index: &mut VolumeIndex, count: usize) {
    index.track(Track::Records);
    let mut next = 1_000_000;
    for _ in 0..4 {
        let mut editor = index.edit();
        for _ in 0..count / 4 {
            let entry = 1 + random.below(editor.rows() - 1) as u32;
            if editor.flags(entry) & flag::GONE != 0 {
                continue;
            }
            let is_dir = editor.is_dir(entry);
            // Changes to a folder that has just been removed are not part of this.
            let mut above = editor.parent(entry);
            while above != 0 && editor.flags(above) & flag::GONE == 0 {
                above = editor.parent(above);
            }
            if above != 0 {
                continue;
            }
            let folder = editor.dir_of(entry).unwrap_or(editor.parent_dir(entry));
            match random.below(6) {
                0 | 1 => {
                    let is_dir = random.below(5) == 0;
                    let (name, facts) = (file_name(random), facts(random, is_dir));
                    editor.insert(folder, &name, Some(next), facts).unwrap();
                    next += 1;
                }
                2 => drop(editor.relocate(entry, folder, &file_name(random))),
                3 => {
                    let facts = facts(random, is_dir);
                    editor.set_facts(entry, facts);
                }
                4 if random.below(4) == 0 || !is_dir => editor.remove(entry),
                _ => {}
            }
        }
    }
}

/// An entry, with everything a search can ask about.
struct Row {
    volume: u32,
    entry: u32,
    name: Vec<u8>,
    /// The name as it is compared: without accents.
    plain: Vec<u8>,
    /// From the mount point down to the folder it is in.
    folders: Vec<Vec<u8>>,
    /// The same without accents.
    plain_folders: Vec<Vec<u8>>,
    is_dir: bool,
    is_hidden: bool,
    size: u64,
    modified: u32,
}

fn lower(mut name: Vec<u8>) -> Vec<u8> {
    name::fold(&mut name);
    name
}

/// What the names here are without accents. This is not the table that the search uses.
fn plain(folded: &[u8]) -> Vec<u8> {
    let mut all: Vec<u32> = Vec::new();
    for cp in name::code_points(folded) {
        match char::from_u32(cp) {
            Some('\u{306}') if all.last() == Some(&('и' as u32)) => *all.last_mut().unwrap() = 'й' as u32,
            Some('\u{300}'..='\u{36F}') => {}
            Some('é') => all.push('e' as u32),
            Some('ё') => all.push('е' as u32),
            Some('ı' | 'İ') => all.push('i' as u32),
            Some('ς') => all.push('σ' as u32),
            Some('\u{212A}') => all.push('k' as u32),
            Some('ß' | 'ẞ') => all.extend(['s' as u32; 2]),
            _ => all.push(cp),
        }
    }
    name::encode_all(&all)
}

fn rows(catalog: &Catalog) -> Vec<Row> {
    let mut all = Vec::new();
    for (volume, index) in catalog.volumes.iter().enumerate() {
        for entry in index.entries() {
            let (mut folders, mut above) = (Vec::new(), index.parent(entry));
            let mut in_hidden = false;
            while above != 0 {
                folders.push(lower(index.name(above)));
                in_hidden |= index.flags(above) & flag::HIDDEN != 0;
                above = index.parent(above);
            }
            folders.push(lower(index.meta.mount.trim_end_matches('\\').into()));
            folders.reverse();
            let plain_folders = folders.iter().map(|folder| plain(folder)).collect();
            let flags = index.flags(entry);
            let is_system_file = flags & flag::SYSTEM != 0 && flags & flag::DIR == 0;
            all.push(Row {
                volume: volume as u32,
                entry,
                name: lower(index.name(entry)),
                plain: plain(&lower(index.name(entry))),
                folders,
                plain_folders,
                is_dir: flags & flag::DIR != 0,
                is_hidden: in_hidden || is_system_file || flags & flag::HIDDEN != 0,
                size: index.size(entry),
                modified: index.modified(entry),
            });
        }
    }
    all
}

/// What a query was made of.
#[derive(Default, Debug)]
struct Wanted {
    words: Vec<Vec<u8>>,
    /// Folders, and the beginning of the name. The flag: only whole names of folders.
    paths: Vec<(Vec<Vec<u8>>, Vec<u8>, bool)>,
    extensions: Vec<Vec<u8>>,
    sizes: Vec<(u64, u64)>,
    dates: Vec<(i64, i64)>,
    disks: Vec<usize>,
}

fn contains(text: &[u8], part: &[u8]) -> bool {
    (0..=text.len().saturating_sub(part.len())).any(|at| text[at..].starts_with(part))
}

/// The fewest mistakes with which `word` occurs anywhere in `text`: the textbook table.
fn mistakes(word: &[u32], text: &[u32]) -> usize {
    let mut table = vec![vec![0; text.len() + 1]; word.len() + 1];
    let mut best = word.len();
    for i in 1..=word.len() {
        table[i][0] = i;
        for j in 1..=text.len() {
            let mut least = (table[i - 1][j] + 1).min(table[i][j - 1] + 1);
            least = least.min(table[i - 1][j - 1] + usize::from(word[i - 1] != text[j - 1]));
            if i > 1 && j > 1 && word[i - 1] == text[j - 2] && word[i - 2] == text[j - 1] {
                least = least.min(table[i - 2][j - 2] + 1);
            }
            table[i][j] = least;
        }
    }
    table[word.len()].iter().for_each(|count| best = best.min(*count));
    best
}

impl Wanted {
    fn admits(&self, row: &Row) -> bool {
        (self.disks.is_empty() || self.disks.contains(&(row.volume as usize)))
            && self.dates.iter().all(|(from, to)| row.modified != 0 && (*from..*to).contains(&i64::from(row.modified)))
            && self.sizes.iter().all(|(least, most)| !row.is_dir && (*least..=*most).contains(&row.size))
            && (self.extensions.is_empty() || !row.is_dir && self.extensions.iter().any(|e| row.name.ends_with(&[b".", &e[..]].concat())))
            && self.paths.iter().all(|(folders, start, is_whole)| {
                row.plain.starts_with(start)
                    && folders.len() <= row.plain_folders.len()
                    && folders
                        .iter()
                        .zip(&row.plain_folders[row.plain_folders.len() - folders.len()..])
                        .enumerate()
                        .all(|(i, (wanted, actual))| actual == wanted || i == 0 && !is_whole && actual.ends_with(wanted))
            })
    }

    fn matches(&self, row: &Row) -> bool {
        self.admits(row) && self.words.iter().all(|word| contains(&row.plain, word))
    }

    /// Whether every word occurs, at least one of them with a mistake.
    fn is_similar(&self, row: &Row) -> bool {
        let text: Vec<u32> = name::code_points(&row.plain).collect();
        let mut has_mistake = false;
        self.admits(row)
            && self.words.iter().all(|word| {
                let chars: Vec<u32> = name::code_points(word).collect();
                let allowed = [0, 1, 2][usize::from(chars.len() >= 4) + usize::from(chars.len() >= 8)];
                let count = if contains(&row.plain, word) { 0 } else { mistakes(&chars, &text) };
                has_mistake |= count > 0;
                count == 0 || count <= allowed
            })
            && has_mistake
    }
}

/// Text as somebody could type it, and what it means.
fn query(random: &mut Random, all: &[Row], catalog: &Catalog) -> (String, Wanted) {
    let mut wanted = Wanted::default();
    let mut tokens: Vec<String> = Vec::new();
    let quote = |text: String| if text.contains(char::is_whitespace) { format!("\"{text}\"") } else { text };
    // Half of the filters fit one file, so that they do not rule out everything when combined.
    let row = &all[random.below(all.len())];
    for _ in 0..1 + random.below(3) {
        match random.below(12) {
            0..=5 => {
                let Ok(source) = std::str::from_utf8(&row.name) else { continue };
                let chars: Vec<char> = source.chars().collect();
                let from = random.below(chars.len());
                let longest = if random.below(3) == 0 { 40 } else { 9 };
                let length = 1 + random.below(longest);
                let mut word: Vec<char> = chars[from..].iter().copied().take(length).collect();
                if random.below(3) == 0 {
                    for _ in 0..1 + random.below(2) {
                        let at = random.below(word.len());
                        match random.below(4) {
                            0 if word.len() > 1 => drop(word.remove(at)),
                            1 => word.insert(at, 'x'),
                            2 => word[at] = 'q',
                            _ if at > 0 => word.swap(at - 1, at),
                            _ => {}
                        }
                    }
                }
                let word: String = word.into_iter().collect();
                if word.contains(['\\', '/', '"', ':']) {
                    continue;
                }
                let folded = name::folded(&word);
                // Capitals that can be undone make no difference.
                let typed: String = word.chars().map(|c| if random.below(4) == 0 { c.to_ascii_uppercase() } else { c }).collect();
                tokens.push(quote(typed));
                // An accent without a letter is as good as nothing.
                wanted.words.extend(Some(plain(&folded)).filter(|word| !word.is_empty()));
            }
            6 | 7 => {
                let count = random.below(row.folders.len().min(4) + 1);
                let mut folders = row.folders[row.folders.len() - count..].to_vec();
                let Ok(name) = std::str::from_utf8(&row.name) else { continue };
                let start: String = name.chars().take(random.below(5)).collect();
                let is_whole = random.below(2) == 0;
                if let Some(first) = folders.first_mut()
                    && !is_whole
                    && let Ok(text) = std::str::from_utf8(first)
                {
                    let skip = random.below(text.chars().count());
                    *first = text.chars().skip(skip).collect::<String>().into_bytes();
                }
                let Ok(parts) = folders.iter().map(|f| std::str::from_utf8(f)).collect::<Result<Vec<_>, _>>() else { continue };
                if count == 0 {
                    continue;
                }
                let slash = random.pick(&["\\", "/"]);
                let text = format!("{}{}{slash}{start}", if is_whole { slash } else { "" }, parts.join(slash));
                // Up to its last slash, a path that begins with a drive needs no quotation marks.
                let is_pasted = begins_with_drive(&text) && !start.contains(char::is_whitespace) && random.below(2) == 0;
                tokens.push(if is_pasted { text } else { quote(text) });
                wanted.paths.push((folders.iter().map(|folder| plain(folder)).collect(), plain(start.as_bytes()), is_whole));
            }
            8 => {
                let some: Vec<&str> = (0..1 + random.below(3)).map(|_| random.pick(EXTENSIONS)).collect();
                tokens.push(format!("{}{}", random.pick(&["ext:", "EXT:", "ext:."]), some.join(",")));
                wanted.extensions.extend(some.iter().map(|e| name::folded(e)));
            }
            9 => {
                let mb = 1u64 << 20;
                let amount = random.below(5) as u64;
                let (text, range) = match random.below(6) {
                    0 => (format!(">{amount}mb"), (amount * mb + 1, u64::MAX)),
                    1 => (format!(">={amount}MB"), (amount * mb, u64::MAX)),
                    2 => (format!("<{}m", amount + 1), (0, (amount + 1) * mb - 1)),
                    3 => (format!("{amount}mb"), (amount * mb, (amount + 1) * mb - 1)),
                    4 => (format!("{amount}..4gb"), (amount, 4 << 30)),
                    _ => (format!("..{amount}"), (0, amount)),
                };
                tokens.push(format!("size:{text}"));
                wanted.sizes.push(range);
            }
            10 => {
                let today = i64::from(NOW - NOW % DAY) - EAST;
                let day = i64::from(DAY);
                let (text, range) = match random.below(6) {
                    0 => ("today".into(), (today, today + day)),
                    1 => ("yesterday".into(), (today - day, today)),
                    2 => ("<=yesterday".into(), (1, today)),
                    3 => (">today".into(), (today + day, i64::MAX)),
                    4 => ("yesterday..today".into(), (today - day, today + day)),
                    _ => {
                        let days = 1 + random.below(400) as i64;
                        (format!("{days}d"), (i64::from(NOW) - days * day, i64::MAX))
                    }
                };
                tokens.push(format!("modified:{text}"));
                wanted.dates.push(range);
            }
            _ => {
                let which = row.volume as usize;
                let meta = &catalog.volumes[which].meta;
                let text = match random.below(3) {
                    0 => meta.mount[..1].to_lowercase(),
                    1 => meta.mount.clone(),
                    _ => format!("\"{}\"", meta.label.to_uppercase()),
                };
                tokens.push(format!("disk:{text}"));
                wanted.disks.push(which);
            }
        }
    }
    // But whoever means two paths has to say so.
    for at in 0..tokens.len() {
        let mut others = tokens[at + 1..].iter().take_while(|other| !other.contains([':', '"']));
        if begins_with_drive(&tokens[at]) && others.any(|other| other.contains(['\\', '/'])) {
            tokens[at] = format!("\"{}\"", tokens[at]);
        }
    }
    (tokens.join(random.pick(&[" ", "  ", "\t", "\u{3000}"])), wanted)
}

fn begins_with_drive(path: &str) -> bool {
    path.get(1..3).is_some_and(|text| [":\\", ":/"].contains(&text))
}

fn compare(seed: u64, changes: usize) -> [usize; 3] {
    let mut random = Random::new(seed);
    let mut volumes = vec![
        volume(&mut random, 5_000, "C:\\", "System Disk"),
        volume(&mut random, 1 + random_size(seed), "D:\\", "Данные"),
        volume(&mut random, 700, "E:\\", "Backup"),
    ];
    if changes > 0 {
        volumes.iter_mut().for_each(|index| change(&mut random, index, changes));
        if seed.is_multiple_of(3) {
            volumes[0].compact();
        }
        if seed.is_multiple_of(2) {
            let path = std::env::temp_dir().join(format!("rustyseek-compare-{}-{seed}.rsk", std::process::id()));
            store::save(&volumes[1], &path).unwrap();
            volumes[1] = store::load(&path).unwrap();
            std::fs::remove_file(path).unwrap();
        }
    }
    let catalog = Catalog { volumes };
    let all = rows(&catalog);
    assert_eq!(all.len(), catalog.len());
    let mut counts = [0; 3];
    for _ in 0..400 {
        let (text, wanted) = query(&mut random, &all, &catalog);
        let parsed = Query::parse(&text, NOW.into(), &FixedZone(EAST));
        assert!(parsed.notes.is_empty(), "{text}: {:?}", parsed.notes);
        let sort = [Sort::Relevance, Sort::Name, Sort::Size, Sort::Modified, Sort::Disk][random.below(5)];
        let options = Options {
            sort,
            reverse: random.below(2) == 0,
            offset: 0,
            limit: usize::MAX,
            show_hidden: random.below(3) > 0,
            similar: random.below(3) > 0,
            now: NOW,
            deadline: None,
        };
        let is_shown = |row: &&Row| options.show_hidden || !row.is_hidden;
        let place = |row: &Row| (row.volume, row.entry);
        let mut exact: Vec<_> = all.iter().filter(is_shown).filter(|row| wanted.matches(row)).map(place).collect();
        let looks_further = options.similar && exact.len() < 10 && wanted.words.iter().any(|word| name::code_points(word).count() >= 4);
        let similar: Vec<_> = match looks_further {
            true => all.iter().filter(is_shown).filter(|row| wanted.is_similar(row)).map(place).collect(),
            false => Vec::new(),
        };
        let got = catalog.search(&parsed, &options);
        let context = format!("seed {seed}: {text:?} {wanted:?} {options:?}");
        assert_eq!((got.total, got.similar), (exact.len() as u64, similar.len() as u64), "{context}");
        counts[0] += usize::from(!exact.is_empty());
        counts[1] += usize::from(!similar.is_empty());
        let mut found: Vec<_> = got.hits.iter().map(|hit| (hit.volume, hit.entry)).collect();
        // In order: what the options ask for, and then the place in the index. Exact and similar
        // names are looked at separately; where the similar ones go is tested next to the search.
        let row_of = |hit: &(u32, u32)| all.iter().find(|row| place(row) == *hit).unwrap();
        let sort = if sort == Sort::Relevance && wanted.words.is_empty() && wanted.paths.is_empty() { Sort::Modified } else { sort };
        let (first, second): (Vec<&Hit>, Vec<&Hit>) =
            got.hits.iter().partition(|hit| exact.binary_search(&(hit.volume, hit.entry)).is_ok());
        for pair in first.windows(2).take(300).chain(second.windows(2).take(300)) {
            let [a, b] = [pair[0], pair[1]].map(|hit| row_of(&(hit.volume, hit.entry)));
            let order = match sort {
                Sort::Relevance => (pair[1].score, b.modified).cmp(&(pair[0].score, a.modified)),
                Sort::Name => a.name.cmp(&b.name),
                Sort::Size => b.size.cmp(&a.size),
                Sort::Modified => b.modified.cmp(&a.modified),
                Sort::Disk => (a.volume, &a.name).cmp(&(b.volume, &b.name)),
            };
            let order = if options.reverse { order.reverse() } else { order };
            assert!(order.then(place(a).cmp(&place(b))).is_lt(), "{context}: {:?} and {:?}", place(a), place(b));
        }
        for _ in 0..3 {
            let (offset, limit) = (random.below(found.len() + 3), random.below(40));
            let page = catalog.search(&parsed, &Options { offset, limit, ..options.clone() });
            let rest: Vec<_> = got.hits.iter().skip(offset).take(limit).collect();
            assert_eq!(page.hits.iter().collect::<Vec<_>>(), rest, "{context}, {limit} from {offset}");
            assert_eq!((page.total, page.similar), (got.total, got.similar), "{context}");
            counts[2] += usize::from(!page.hits.is_empty());
        }
        found.sort_unstable();
        exact.extend(similar);
        exact.sort_unstable();
        assert_eq!(found, exact, "{context}");
    }
    counts
}

/// Around the sizes at which the shortcuts change: 32 and 2048 entries.
fn random_size(seed: u64) -> usize {
    [1, 30, 31, 32, 33, 63, 2046, 2047, 2048, 2049, 4095, 4096][seed as usize % 12]
}

/// Many indexes at the same time. Each kind of result must have been there often enough.
fn compare_all(seeds: Range<u64>, changes: usize) {
    let all: Vec<[usize; 3]> = seeds.into_par_iter().map(|seed| compare(seed, changes)).collect();
    let sums = [0, 1, 2].map(|kind| all.iter().map(|counts| counts[kind]).sum::<usize>());
    assert!(sums.iter().all(|sum| *sum > 500), "{sums:?}");
}

#[test]
fn a_new_index_agrees_with_a_simple_search() {
    compare_all(0..24, 0);
}

#[test]
fn a_changed_index_agrees_with_a_simple_search() {
    compare_all(100..124, 3_000);
}

/// Text that nobody would type on purpose. A null is left out; see `a_null_in_the_text_does_no_harm`.
#[test]
fn no_text_ends_the_search() {
    let mut random = Random::new(5);
    let pieces = [
        "ext:",
        "size:",
        "modified:",
        "disk:",
        "\"",
        "\"",
        " ",
        " ",
        "\\",
        "/",
        ":",
        ".",
        ",",
        "..",
        ">",
        "<",
        "=",
        "-",
        "0",
        "7",
        "2024",
        "99999999999999999999",
        "kb",
        "tb",
        "d",
        "h",
        "w",
        "today",
        "c",
        "C:",
        "a",
        "report",
        "Report",
        "é",
        "e\u{301}",
        "\u{301}",
        "İ",
        "ς",
        "ß",
        "文",
        "🎉",
        "\u{FFFD}",
        "\u{1}",
        "\u{7F}",
        "\u{85}",
        "\u{A0}",
        "\u{200B}",
        "\u{FEFF}",
        "\u{10FFFF}",
        "\r",
        "\t",
    ];
    let long = "x".repeat(300);
    for round in 0..60 {
        let sizes = [0, 1, 2, 31, 33, 2_050];
        let mut volumes: Vec<_> = (0..random.below(4)).map(|_| volume(&mut random, sizes[round % 6], "C:\\", "")).collect();
        if round % 2 == 1 {
            volumes.iter_mut().filter(|index| index.len() > 1).for_each(|index| change(&mut random, index, 400));
        }
        let catalog = Catalog { volumes };
        for _ in 0..400 {
            let mut text: String = (0..random.below(9)).map(|_| random.pick(&pieces)).collect();
            if random.below(20) == 0 {
                text += &long;
            }
            let query = Query::parse(&text, i64::from(NOW), &FixedZone(EAST));
            let sort = [Sort::Relevance, Sort::Name, Sort::Size, Sort::Modified, Sort::Disk][random.below(5)];
            let (reverse, similar) = (random.below(2) == 0, random.below(2) == 0);
            let options = Options { sort, reverse, similar, limit: usize::MAX, now: NOW, ..Options::default() };
            let all = catalog.search(&query, &options);
            assert_eq!(all.hits.len() as u64, all.total + all.similar, "{text:?}");
            let page = catalog.search(&query, &Options { offset: 1, limit: 2, ..options });
            assert_eq!(page.hits, all.hits.iter().skip(1).take(2).copied().collect::<Vec<_>>(), "{text:?}");
            all.hits.iter().for_each(|hit| assert!(!name::display(&catalog.volume(hit).path(hit.entry)).is_empty()));
        }
    }
}
