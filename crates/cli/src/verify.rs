//! Checks an index against the drive itself by listing every folder and comparing names, sizes,
//! dates and attributes. For an index read from an NTFS file table this is an independent check:
//! the two methods share no code.

use std::collections::HashMap;
use std::fs;
use std::io;
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::os::windows::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::time::Instant;

use rayon::Scope;
use rustyseek_core::index::Children;
use rustyseek_core::time::filetime_to_unix;
use rustyseek_core::{EntryId, Source, VolumeIndex, flag, name};
use rustyseek_indexer::folders::{default_threads, inside, verbatim};
use rustyseek_win::WindowsZone;

use crate::args::Args;
use crate::data;
use crate::show::{Out, count, date, printable};

/// Clocks and delayed writes make changes shortly before that moment look like changes after it.
const MARGIN: i64 = 5;

pub fn run(args: Args, out: &mut Out) -> Result<(), String> {
    let wanted = args.drives()?;
    let catalog = data::load()?;
    let mut wrong = 0;
    for volume in data::choose(&catalog, &wanted)? {
        let started = Instant::now();
        let check = Check::of(volume);
        let problems = check.problems.into_inner().unwrap_or_else(|e| e.into_inner());
        let late = check.late.into_inner().unwrap_or_else(|e| e.into_inner());
        let compared = check.compared.into_inner();
        out.line(&format!(
            "{}  compared {} entries in {} folders in {:.1} s",
            volume.meta.mount,
            count(compared),
            count(check.folders.into_inner()),
            started.elapsed().as_secs_f64()
        ));
        out.line(&format!(
            "      {} differences explained by changes after {}, when the index was up to date",
            count(check.explained.into_inner()),
            date(volume.meta.current_at, &WindowsZone)
        ));
        out.line(&format!("      {} folders could not be listed, so their contents were not compared", count(check.unlisted.into_inner())));
        out.line(&format!(
            "      {} entries, {} of them folders, with a size or date that Windows had not brought up to date everywhere",
            count(late.len() as u64),
            count(check.late_folders.into_inner())
        ));
        list(&late, out);
        out.line(&format!("      {} unexplained differences", count(problems.len() as u64)));
        list(&problems, out);
        if !problems.is_empty() && folders_keep_their_date(&volume.meta.file_system) {
            out.line("      This file system does not date changes in a folder. So what has gone or got another name since then is counted here, too.");
        }
        wrong += problems.len();
        if !is_normal(late.len(), compared) {
            // This many would mean that sizes or dates are read wrongly.
            wrong += late.len();
        }
    }
    if wrong > 0 { Err(format!("the index differs from the drive in {wrong} places")) } else { Ok(()) }
}

/// Whether a folder keeps its date when something is added to it, renamed in it or removed from it.
/// So it is with FAT32 and exFAT.
fn folders_keep_their_date(file_system: &str) -> bool {
    file_system.to_ascii_uppercase().contains("FAT")
}

/// Whether it can be expected that Windows disagrees with itself about that many entries.
fn is_normal(late: usize, compared: u64) -> bool {
    late as u64 <= (compared / 1000).max(10)
}

fn list(items: &[String], out: &mut Out) {
    const SHOWN: usize = 25;
    for item in items.iter().take(SHOWN) {
        out.line(&format!("        {}", printable(item)));
    }
    if items.len() > SHOWN {
        out.line(&format!("        and {} more", count((items.len() - SHOWN) as u64)));
    }
}

struct Check<'a> {
    index: &'a VolumeIndex,
    children: Children,
    compared: AtomicU64,
    folders: AtomicU64,
    unlisted: AtomicU64,
    explained: AtomicU64,
    /// Entries where Windows itself disagrees about size or date. It may not update what a
    /// folder says about a file, or even the file's own date, until the last program closes it.
    late: Mutex<Vec<String>>,
    late_folders: AtomicU64,
    problems: Mutex<Vec<String>>,
}

impl<'a> Check<'a> {
    fn of(index: &'a VolumeIndex) -> Self {
        let check = Self {
            index,
            children: index.children(),
            compared: AtomicU64::new(0),
            folders: AtomicU64::new(0),
            unlisted: AtomicU64::new(0),
            explained: AtomicU64::new(0),
            late: Mutex::default(),
            late_folders: AtomicU64::new(0),
            problems: Mutex::default(),
        };
        let root = verbatim(&index.meta.mount);
        match rayon::ThreadPoolBuilder::new().num_threads(default_threads()).build() {
            Ok(pool) => pool.scope(|scope| check.folder(scope, root, 0)),
            Err(_) => rayon::scope(|scope| check.folder(scope, root, 0)),
        }
        check
    }

    fn folder<'s>(&'s self, scope: &Scope<'s>, path: PathBuf, folder: EntryId) {
        let on_disk: Result<HashMap<Vec<u8>, fs::Metadata>, io::Error> = fs::read_dir(&path).and_then(|listing| {
            listing
                .map(|entry| {
                    let entry = entry?;
                    let mut name = Vec::new();
                    name::push_utf16(&mut name, entry.file_name().encode_wide());
                    Ok((name, entry.metadata()?))
                })
                .collect()
        });
        let Ok(mut on_disk) = on_disk else {
            self.unlisted.fetch_add(1, Relaxed);
            return;
        };
        self.folders.fetch_add(1, Relaxed);
        for &entry in self.index.dir_of(folder).map_or(&[][..], |dir| self.children.of(dir)) {
            self.compared.fetch_add(1, Relaxed);
            let name = self.index.name(entry);
            let child = inside(&path, std::ffi::OsString::from_wide(&name::to_utf16(&name)));
            let Some(listed) = on_disk.remove(&name) else {
                self.difference(&path, &child, "is in the index but not on the drive");
                continue;
            };
            // A listing can be out of date for files that are open or have several names, and for
            // folders in which something has changed. They know better themselves, and so should
            // an index, unless it was made from listings.
            let agrees = self.agrees(entry, &listed);
            if !agrees || self.index.is_dir(entry) && self.index.meta.source == Source::Mft {
                match fs::symlink_metadata(&child) {
                    Ok(actual) => self.compare(entry, &path, &child, &actual),
                    Err(_) if agrees => {}
                    Err(_) => self.difference(&path, &child, "differs and cannot be opened"),
                }
            }
            if self.index.is_dir(entry) && listed.is_dir() {
                scope.spawn(move |scope| self.folder(scope, child, entry));
            }
        }
        for name in on_disk.keys() {
            self.compared.fetch_add(1, Relaxed);
            let child = inside(&path, std::ffi::OsString::from_wide(&name::to_utf16(name)));
            self.difference(&path, &child, "is on the drive but not in the index");
        }
    }

    fn compare(&self, entry: EntryId, folder: &Path, path: &Path, actual: &fs::Metadata) {
        let (size, modified) = (actual.file_size(), filetime_to_unix(actual.last_write_time()));
        if self.agrees(entry, actual) {
            return;
        }
        if self.is_new(modified) {
            self.explained.fetch_add(1, Relaxed);
            return;
        }
        let what = format!(
            "has size {size}, date {modified}, attributes {:#x}; the index says {}, {}, {:#x}",
            actual.file_attributes(),
            self.index.size(entry),
            self.index.modified(entry),
            self.index.flags(entry)
        );
        // Windows reads the date of a folder it may not open from the folder above, where it can
        // be older than the date in the file table.
        let stale_folder = self.index.meta.source == Source::Mft && self.index.is_dir(entry);
        if self.same_kind(entry, actual) && (modified >= self.index.modified(entry) || stale_folder) {
            self.late_folders.fetch_add(self.index.is_dir(entry).into(), Relaxed);
            push(&self.late, format!("{} {what}", plain(path)));
        } else {
            self.difference(folder, path, &what);
        }
    }

    fn agrees(&self, entry: EntryId, actual: &fs::Metadata) -> bool {
        self.same_kind(entry, actual)
            && self.index.modified(entry) == filetime_to_unix(actual.last_write_time())
            && (self.index.is_dir(entry) || self.index.size(entry) == actual.file_size())
    }

    fn same_kind(&self, entry: EntryId, actual: &fs::Metadata) -> bool {
        let attributes = actual.file_attributes();
        let flags = self.index.flags(entry);
        let same = |bit: u32, value: u8| (attributes & bit != 0) == (flags & value != 0);
        same(0x10, flag::DIR) && same(0x2, flag::HIDDEN) && same(0x4, flag::SYSTEM)
    }

    fn is_new(&self, modified: u32) -> bool {
        i64::from(modified) >= self.index.meta.current_at - MARGIN
    }

    /// Records a difference, unless the folder has changed since the index was up to date. Adding,
    /// removing or renaming anything updates the date of the folder that contains it, but not on all
    /// file systems: see [`folders_keep_their_date`].
    fn difference(&self, folder: &Path, path: &Path, what: &str) {
        let changed =
            |p: &Path| fs::symlink_metadata(p).is_ok_and(|m| self.is_new(filetime_to_unix(m.last_write_time().max(m.creation_time()))));
        if changed(folder) || changed(path) {
            self.explained.fetch_add(1, Relaxed);
        } else {
            push(&self.problems, format!("{} {what}", plain(path)));
        }
    }
}

fn push(list: &Mutex<Vec<String>>, item: String) {
    list.lock().unwrap_or_else(|e| e.into_inner()).push(item);
}

/// The path as people write it, without the prefix that allows long paths.
fn plain(path: &Path) -> String {
    path.display().to_string().replacen(r"\\?\", "", 1)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::windows::fs::OpenOptionsExt;
    use std::process::Command;
    use std::time::{Duration, SystemTime};

    use rustyseek_core::VolumeMeta;
    use rustyseek_indexer::{Progress, folders, unix_now};

    struct Folder(PathBuf);

    impl Drop for Folder {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn sorted(list: &Mutex<Vec<String>>, folder: &Folder) -> Vec<String> {
        let mut list = list.lock().unwrap().clone();
        list.sort();
        list.iter().map(|line| line.replace(&format!("{}\\", folder.0.display()), "")).collect()
    }

    #[test]
    fn a_file_in_use_does_not_make_a_small_drive_faulty() {
        assert!(is_normal(0, 0) && is_normal(1, 2) && is_normal(10, 500) && is_normal(4_000, 4_000_000));
        assert!(!is_normal(11, 500) && !is_normal(4_001, 4_000_000));
    }

    /// Does to a folder what a faulty index would get wrong about it.
    #[test]
    fn every_kind_of_error_is_noticed() {
        let folder = Folder(std::env::temp_dir().join(format!("rustyseek-verify-{}", std::process::id())));
        let _ = fs::remove_dir_all(&folder.0);
        let at = |name: &str| folder.0.join(name);
        fs::create_dir_all(at("inside")).unwrap();
        for name in ["same", "gone", "older", "grown", "hidden", "renamed", r"inside\same"] {
            fs::write(at(name), b"1234").unwrap();
        }
        let yesterday = SystemTime::now() - Duration::from_secs(86_400);
        let set_folder_date = |date| {
            let folder = fs::File::options().access_mode(0x100).custom_flags(0x0200_0000).open(at("inside")).unwrap();
            folder.set_modified(date).unwrap();
        };
        set_folder_date(yesterday);
        let mount = format!("{}\\", folder.0.display());
        // As if the scan came after the changes below, so that they cannot be excused by it.
        let meta = VolumeMeta::new("test", mount.clone(), "NTFS", Source::Folders, unix_now() + 3600);
        let mut index = folders::scan(&mount, meta, 4, &Progress::default());

        let check = Check::of(&index);
        assert_eq!((check.compared.load(Relaxed), check.folders.load(Relaxed), check.unlisted.load(Relaxed)), (8, 2, 0));
        assert!(sorted(&check.problems, &folder).is_empty() && sorted(&check.late, &folder).is_empty());

        fs::remove_file(at("gone")).unwrap();
        fs::rename(at("renamed"), at("another")).unwrap();
        assert!(Command::new("attrib").arg("+h").arg(at("hidden")).status().unwrap().success());
        let date = fs::metadata(at("grown")).unwrap().modified().unwrap();
        fs::write(at("grown"), b"123456").unwrap();
        let set_date = |name: &str, date| fs::File::options().write(true).open(at(name)).unwrap().set_modified(date).unwrap();
        set_date("grown", date);
        set_date("older", date - Duration::from_secs(86_400));

        let check = Check::of(&index);
        let problems = sorted(&check.problems, &folder);
        let starts = [
            "another is on the drive but not",
            "gone is in the index but not",
            "hidden has size 4,",
            "older has size 4,",
            "renamed is in the index but not",
        ];
        assert_eq!(problems.len(), starts.len(), "{problems:#?}");
        assert!(problems.iter().zip(starts).all(|(problem, start)| problem.starts_with(start)), "{problems:#?}");
        let late = sorted(&check.late, &folder);
        assert!(late.len() == 1 && late[0].starts_with("grown has size 6,"), "{late:#?}");

        // An older folder date is an error of a folder scan, but the file table can know better.
        set_folder_date(yesterday - Duration::from_secs(3_600));
        let count = |check: &Check| (check.problems.lock().unwrap().len(), check.late.lock().unwrap().len());
        assert_eq!(count(&Check::of(&index)), (6, 1));
        index.meta.source = Source::Mft;
        assert_eq!(count(&Check::of(&index)), (5, 2));

        // A new file gives its folder another date, which the folder above may not know yet.
        set_folder_date(yesterday);
        assert_eq!(count(&Check::of(&index)), (5, 1));
        fs::write(at(r"inside\new"), b"1").unwrap();
        let check = Check::of(&index);
        assert_eq!(count(&check), (6, 2));
        assert!(sorted(&check.late, &folder)[1].starts_with("inside has size 0,"));
        assert_eq!(check.late_folders.load(Relaxed), 1);

        // After an earlier scan, the same differences are changes.
        index.meta.current_at = unix_now() - 3600;
        let check = Check::of(&index);
        assert!(sorted(&check.problems, &folder).is_empty() && sorted(&check.late, &folder).is_empty());
        assert_eq!(check.explained.load(Relaxed), 8);
    }
}
