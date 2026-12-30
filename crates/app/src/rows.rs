//! Puts apps, settings, things opened before, and files into one list.

use std::collections::{HashMap, HashSet};

use rustyseek_core::loose::Words;
use rustyseek_core::{Query, name};
use rustyseek_gui::App;
use rustyseek_wire::Item;

use crate::settings;
use crate::store::{History, Opened, Target};

/// Something in the results.
#[derive(Clone, Debug, PartialEq)]
pub struct Row {
    pub target: Target,
    pub name: String,
    /// The folder of a file, or what else it is.
    pub place: String,
    pub is_folder: bool,
    pub is_hidden: bool,
    /// Unknown for things that did not come from the index.
    pub size: Option<u64>,
    pub modified: u32,
    /// Opened with this program before.
    pub is_known: bool,
}

/// How many of each to mix into the files.
const MOST_APPS: usize = 5;
const MOST_SETTINGS: usize = 3;
const MOST_KNOWN: usize = 6;
/// An app is more likely to be meant than a file with the same name.
const BONUS_FOR_APPS: i32 = 60;
/// Every word is at least the beginning of a word in the name.
const GOOD: i32 = 550;

impl Row {
    pub fn of_item(item: &Item) -> Self {
        let (folder, own) = item.path.split_at(usize::from(item.name).min(item.path.len()));
        let shown = |bytes: &[u8]| name::display(bytes).into_owned();
        // The root of a drive has no name of its own.
        let (name, place) = if own.is_empty() { (shown(&item.path), String::new()) } else { (shown(own), shown(without_end(folder))) };
        Self {
            target: Target::File(item.path.clone()),
            name,
            place,
            is_folder: item.is_folder,
            is_hidden: item.is_hidden,
            size: (!item.is_folder).then_some(item.size),
            modified: item.modified,
            is_known: false,
        }
    }

    fn local(target: Target, name: &str, is_folder: bool) -> Self {
        let place = match &target {
            Target::File(path) => {
                let end = path.iter().rposition(|byte| *byte == b'\\').map_or(0, |at| at + 1);
                name::display(without_end(&path[..end])).into_owned()
            }
            Target::App(_) => "App".into(),
            Target::Setting(_) => "Windows setting".into(),
        };
        Self { target, name: name.into(), place, is_folder, is_hidden: false, size: None, modified: 0, is_known: false }
    }
}

/// Whoever has two versions of an app needs to know which one this is.
fn place_of(app: &App) -> String {
    app.folder.as_ref().map_or("App".into(), |folder| format!("App in {folder}"))
}

/// `C:\Users\` without the last character, but `C:\` as it is.
fn without_end(folder: &[u8]) -> &[u8] {
    if folder.len() > 3 { folder.strip_suffix(b"\\").unwrap_or(folder) } else { folder }
}

/// What this PC knows without the index.
#[derive(Default)]
pub struct Local {
    pub apps: Vec<App>,
    pub history: History,
    /// Files in the history that do not exist at the moment.
    pub missing: HashSet<Vec<u8>>,
}

impl Local {
    fn exists(&self, target: &Target) -> bool {
        match target {
            Target::File(path) => !self.missing.contains(path),
            // Programs are uninstalled. Before the list has been read all of them are believed.
            Target::App(id) => self.apps.is_empty() || self.apps.iter().any(|app| app.id == id.as_str()),
            Target::Setting(_) => true,
        }
    }

    /// What was opened most, for when nothing has been typed yet.
    pub fn recent(&self, most: usize, now: i64) -> Vec<Row> {
        let known = self.history.best(now).into_iter().filter(|opened| self.exists(&opened.target));
        let row = |opened: &Opened| {
            let app = self.apps.iter().find(|app| matches!(&opened.target, Target::App(id) if app.id == id.as_str()));
            let row = Row::local(opened.target.clone(), &opened.name, opened.is_folder);
            Row { is_known: true, place: app.map_or(row.place, place_of), ..row }
        };
        known.map(row).take(most).collect()
    }

    /// Whether anything here fits.
    pub fn knows(&self, query: &Query) -> bool {
        !self.mix(query, &[], 0).is_empty()
    }

    /// Everything that fits, the best first. `files` are in the right order already.
    pub fn mix(&self, query: &Query, files: &[Item], now: i64) -> Vec<Row> {
        let Some(words) = Words::new(query) else { return files.iter().map(Row::of_item).collect() };
        let bonus: HashMap<&Target, i32> = self.history.all.iter().map(|opened| (&opened.target, opened.bonus(now))).collect();
        let bonus_of = |target: &Target| bonus.get(target).copied().unwrap_or(0);
        let mut rated: Vec<(i32, Row)> = Vec::new();
        let mut add = |most: usize, mut some: Vec<(i32, Row)>| {
            some.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.name.len().cmp(&b.1.name.len())).then_with(|| a.1.name.cmp(&b.1.name)));
            some.truncate(most);
            rated.append(&mut some);
        };
        let apps = self.apps.iter().filter_map(|app| {
            let target = Target::App(app.id.to_str()?.into());
            let bonus = bonus_of(&target);
            let points = words.rate(&app.name, "").filter(|points| *points >= GOOD || bonus > 0)?;
            Some((
                points + bonus + BONUS_FOR_APPS,
                Row { is_known: bonus > 0, place: place_of(app), ..Row::local(target, &app.name, false) },
            ))
        });
        add(MOST_APPS, apps.collect());
        let pages = settings::PAGES.iter().filter_map(|(name, address, also)| {
            let target = Target::Setting(format!("ms-settings:{address}"));
            let bonus = bonus_of(&target);
            let points = words.rate(name, also).filter(|points| *points >= GOOD || bonus > 0)?;
            Some((points + bonus, Row { is_known: bonus > 0, ..Row::local(target, name, false) }))
        });
        add(MOST_SETTINGS, pages.collect());
        // The index has better information about the same files.
        let in_index: HashMap<&[u8], &Item> = files.iter().map(|item| (item.path.as_slice(), item)).collect();
        let known = self.history.all.iter().filter_map(|opened| {
            let Target::File(path) = &opened.target else { return None };
            let points = words.rate(&opened.name, "")? + opened.bonus(now);
            let row = match in_index.get(path.as_slice()) {
                Some(item) => Row::of_item(item),
                None if self.missing.contains(path) => return None,
                None => Row::local(opened.target.clone(), &opened.name, opened.is_folder),
            };
            Some((points, Row { is_known: true, ..row }))
        });
        add(MOST_KNOWN, known.collect());
        rated.sort_by_key(|(points, _)| std::cmp::Reverse(*points));

        // The files keep their order: none gets more points than the one before.
        let above: HashSet<Target> = rated.iter().map(|(_, row)| row.target.clone()).collect();
        let mut rows = Vec::with_capacity(rated.len() + files.len());
        let mut rated = rated.into_iter().peekable();
        let mut limit = i32::MAX;
        for row in files.iter().map(Row::of_item) {
            limit = limit.min(words.rate(&row.name, "").unwrap_or(0));
            while let Some((_, better)) = rated.next_if(|(points, _)| *points >= limit) {
                rows.push(better);
            }
            if !above.contains(&row.target) {
                rows.push(row);
            }
        }
        rows.extend(rated.map(|(_, row)| row));
        rows
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustyseek_core::time::FixedZone;

    fn query(text: &str) -> Query {
        Query::parse(text, 0, &FixedZone(0))
    }

    fn item(path: &str) -> Item {
        let name = path.trim_end_matches('\\').rfind('\\').map_or(0, |at| at + 1) as u16;
        Item { path: path.into(), name, size: 5, ..Item::default() }
    }

    fn local(apps: &[&str]) -> Local {
        let app = |name: &&str| App { name: (*name).into(), id: format!("id {name}").into(), folder: None };
        Local { apps: apps.iter().map(app).collect(), ..Local::default() }
    }

    fn names(rows: &[Row]) -> Vec<&str> {
        rows.iter().map(|row| row.name.as_str()).collect()
    }

    #[test]
    fn apps_come_before_files_that_fit_no_better() {
        let local = local(&["Visual Studio Code", "Notepad", "Code Blocks", "Barcode Scanner"]);
        let files = [item(r"C:\code"), item(r"C:\code.txt"), item(r"C:\x\my code.txt")];
        let rows = local.mix(&query("code"), &files, 0);
        assert_eq!(names(&rows), ["code", "Code Blocks", "code.txt", "Visual Studio Code", "my code.txt"]);
        assert_eq!((rows[0].place.as_str(), rows[1].place.as_str(), rows[4].place.as_str()), (r"C:\", "App", r"C:\x"));
        // Filters ask for files.
        assert_eq!(names(&local.mix(&query("ext:txt code"), &files[1..2], 0)), ["code.txt"]);
    }

    #[test]
    fn opening_something_once_is_enough_to_find_it_first() {
        let mut local = local(&["Report a Problem", "Report Studio"]);
        let files = [item(r"C:\reports"), item(r"C:\x\Annual report.txt")];
        let mix = |local: &Local, now: i64| names(&local.mix(&query("report"), &files, now)).join(", ");
        assert_eq!(mix(&local, 0), "Report Studio, Report a Problem, reports, Annual report.txt");
        local.history.add(Target::File(r"C:\x\Annual report.txt".into()), "Annual report.txt", false, 0);
        assert_eq!(mix(&local, 0), "Annual report.txt, Report Studio, Report a Problem, reports");
        // Only something with exactly this name is more likely.
        let exact = [item(r"C:\report"), files[1].clone()];
        assert_eq!(names(&local.mix(&query("report"), &exact, 0))[..2], ["report", "Annual report.txt"]);
        // Half a year later that means little.
        assert_eq!(mix(&local, 180 * 86_400), "Report Studio, Report a Problem, reports, Annual report.txt");
        // A name that begins like this counts more than one that has it somewhere, however often that was opened.
        (0..500).for_each(|_| local.history.add(Target::File(r"C:\x\Annual report.txt".into()), "Annual report.txt", false, 0));
        let files = [item(r"C:\port.txt")];
        assert_eq!(names(&local.mix(&query("port"), &files, 0))[..2], ["port.txt", "Annual report.txt"]);
    }

    #[test]
    fn two_versions_of_an_app_show_their_folders() {
        let mut local = local(&["Unity", "Notepad"]);
        local.apps[0].folder = Some(r"D:\Unity 6".into());
        local.apps.push(App { name: "Unity".into(), id: "other".into(), folder: Some(r"D:\Unity 5".into()) });
        let places = |rows: &[Row]| rows.iter().map(|row| row.place.clone()).collect::<Vec<_>>();
        assert_eq!(places(&local.mix(&query("unity"), &[], 0)), [r"App in D:\Unity 6", r"App in D:\Unity 5"]);
        local.history.add(Target::App("other".into()), "Unity", false, 0);
        local.history.add(Target::App("id Notepad".into()), "Notepad", false, 0);
        let mut recent = places(&local.recent(9, 0));
        recent.sort();
        assert_eq!(recent, ["App", r"App in D:\Unity 5"]);
    }

    #[test]
    fn settings_are_found_by_what_people_call_them() {
        let rows = local(&[]).mix(&query("dark mode"), &[], 0);
        assert_eq!(rows[0].target, Target::Setting("ms-settings:colors".into()));
        assert_eq!(names(&local(&[]).mix(&query("displ"), &[], 0))[0], "Display");
        assert_eq!(names(&local(&[]).mix(&query("wifi"), &[], 0)), ["Wi-Fi"]);
        for (text, page) in [("звук", "Sound"), ("обои", "Background"), ("тёмная тема", "Colors"), ("удалённый", "Remote Desktop")]
        {
            assert_eq!(names(&local(&[]).mix(&query(text), &[], 0))[0], page, "{text}");
        }
    }

    #[test]
    fn what_was_opened_before_comes_first() {
        let mut local = local(&["Report Builder"]);
        let old = r"D:\old\annual report 2019.pdf";
        local.history.add(Target::File(old.into()), "annual report 2019.pdf", false, 0);
        local.history.add(Target::File(r"D:\gone\report.pdf".into()), "report.pdf", false, 0);
        local.missing.insert(r"D:\gone\report.pdf".into());
        let files = [item(r"C:\report"), item(old), item(r"C:\report b")];
        let rows = local.mix(&query("report"), &files, 0);
        assert_eq!(names(&rows), ["report", "annual report 2019.pdf", "Report Builder", "report b"]);
        assert!(rows[1].is_known && rows[1].size == Some(5), "with everything that the index knows");
        // Even if the index does not return it among the first.
        let rows = local.mix(&query("rep"), &[], 0);
        assert_eq!(names(&rows)[..2], ["annual report 2019.pdf", "Report Builder"]);
        assert_eq!(names(&local.recent(9, 0)), ["annual report 2019.pdf"]);
    }

    #[test]
    fn nothing_is_listed_twice_or_lost() {
        let mut local = local(&["a app", "ab", "abc", "abcd", "a5", "a6", "a7"]);
        let files: Vec<Item> = (0..50).map(|i| item(&format!(r"C:\a{i}"))).collect();
        (0..20).for_each(|i| local.history.add(Target::File(format!(r"C:\a{i}").into()), &format!("a{i}"), false, 0));
        let rows = local.mix(&query("a"), &files, 0);
        let targets: HashSet<_> = rows.iter().map(|row| &row.target).collect();
        assert_eq!(targets.len(), rows.len());
        assert!(files.iter().all(|file| targets.contains(&Target::File(file.path.clone()))));
        assert_eq!(rows.iter().filter(|row| matches!(row.target, Target::App(_))).count(), MOST_APPS);
    }

    #[test]
    fn a_drive_and_strange_names_can_be_shown() {
        let root = Row::of_item(&Item { path: r"C:\".into(), name: 3, is_folder: true, ..Item::default() });
        assert_eq!((root.name.as_str(), root.place.as_str(), root.size), (r"C:\", "", None));
        let odd = Row::of_item(&Item { path: vec![b'C', b':', b'\\', 0xED, 0xA0, 0x80], name: 3, ..Item::default() });
        assert_eq!(odd.name.chars().count(), 1);
        assert_eq!(Row::of_item(&Item::default()).name, "");
    }
}
