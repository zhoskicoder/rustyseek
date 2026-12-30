//! Indexing by listing every folder, many at a time.
//!
//! Works on every file system and without administrator rights, but sees only what the current
//! user may see, and is far slower than reading an MFT.

use std::collections::HashSet;
use std::ffi::OsStr;
use std::fs;
use std::io;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering::Relaxed};
use std::sync::{Arc, Mutex};

use rayon::{Scope, ThreadPool};
use rustyseek_core::index::Key;
use rustyseek_core::time::filetime_to_unix;
use rustyseek_core::{Builder, NewEntry, Skip, Source, Unreadable, VolumeIndex, VolumeMeta, flag, name};
use rustyseek_win::{explain, is_same_folder};

use crate::Progress;

/// Listing such a folder would make a cloud provider download its contents list.
const RECALL_ON_OPEN: u32 = 0x4_0000;

const ROOT: Key = Key { number: 0, sequence: 0 };

/// Listing folders waits for the drive most of the time, so more threads than cores help.
pub fn default_threads() -> usize {
    std::thread::available_parallelism().map_or(8, |n| n.get() * 2).clamp(4, 32)
}

/// Lists everything below `root`. Junctions and symbolic links are recorded but not followed.
pub fn scan(root: &str, meta: VolumeMeta, threads: usize, progress: &Progress) -> VolumeIndex {
    let pool = rayon::ThreadPoolBuilder::new().num_threads(threads).build();
    scan_with(pool.as_ref().ok(), verbatim(root), meta, progress)
}

/// The path of something inside a folder. The name is taken as it is. `Path::join` would leave the
/// folder for a name such as `C:`, which Windows does not allow but other systems do.
pub fn inside(folder: &Path, name: impl AsRef<OsStr>) -> PathBuf {
    let mut path = folder.as_os_str().to_owned();
    if path.as_encoded_bytes().last() != Some(&b'\\') {
        path.push("\\");
    }
    path.push(name);
    path.into()
}

/// As [`scan`], with threads that are already there. Searches use the threads that rayon provides
/// by itself, so waiting for a drive should not happen on those.
pub(crate) fn scan_with(pool: Option<&ThreadPool>, root: PathBuf, meta: VolumeMeta, progress: &Progress) -> VolumeIndex {
    run(pool, root, meta, progress, false)
}

/// `follows_links` treats links as folders, as some servers do with their own. Only tests use that.
fn run(pool: Option<&ThreadPool>, root: PathBuf, mut meta: VolumeMeta, progress: &Progress, follows_links: bool) -> VolumeIndex {
    meta.source = Source::Folders;
    let (builder, unreadable, next_dir) = (Mutex::new(Builder::new(ROOT)), Mutex::default(), AtomicU32::new(1));
    let scan = Scan { builder, unreadable, next_dir, progress, follows_links };
    let dates = fs::metadata(&root).map_or((0, 0), |root| dates(&root));
    let root = Arc::new(Folder { path: root, dates, around: None });
    match pool {
        Some(pool) => pool.scope(|scope| scan.visit(scope, root, ROOT)),
        None => rayon::scope(|scope| scan.visit(scope, root, ROOT)),
    }
    meta.unreadable = scan.unreadable.into_inner().unwrap_or_else(|e| e.into_inner());
    meta.unreadable.sort_by(|a, b| a.path.cmp(&b.path));
    let builder = scan.builder.into_inner().unwrap_or_else(|e| e.into_inner());
    builder.finish(meta, Skip::default()).0
}

struct Scan<'a> {
    builder: Mutex<Builder>,
    unreadable: Mutex<Vec<Unreadable>>,
    next_dir: AtomicU32,
    progress: &'a Progress,
    follows_links: bool,
}

/// A folder on the way to one that is being listed.
struct Folder {
    path: PathBuf,
    dates: (u64, u64),
    around: Option<Arc<Self>>,
}

impl Folder {
    /// Whether this is also one of the folders around it, which would never end. A damaged drive can
    /// have such folders, and so can a server that follows links without telling.
    fn is_inside_itself(&self) -> bool {
        let around = std::iter::successors(self.around.as_deref(), |folder| folder.around.as_deref());
        // The dates are known already. Windows is only asked if they are the same.
        around.filter(|folder| folder.dates == self.dates).any(|folder| is_same_folder(&folder.path, &self.path))
    }
}

impl Drop for Folder {
    /// Lets go of the folders around it one after the other. Paths can have thousands of parts, and with
    /// the usual recursion the stack would not be large enough for all of them.
    fn drop(&mut self) {
        let mut next = self.around.take();
        while let Some(mut folder) = next.and_then(Arc::into_inner) {
            next = folder.around.take();
        }
    }
}

/// When something was created and last changed.
fn dates(metadata: &fs::Metadata) -> (u64, u64) {
    (metadata.creation_time(), metadata.last_write_time())
}

struct Row {
    name_end: usize,
    key: Key,
    size: u64,
    modified: u32,
    flags: u8,
}

impl Scan<'_> {
    fn visit<'s>(&'s self, scope: &Scope<'s>, folder: Arc<Folder>, key: Key) {
        if self.progress.is_stopped() {
            return;
        }
        let listing = match fs::read_dir(&folder.path) {
            Ok(listing) => listing,
            Err(error) => return self.report(&folder.path, &error),
        };
        let mut names = Vec::new();
        let mut rows: Vec<Row> = Vec::new();
        // The folders in here that are to be listed, and their rows.
        let mut children = Vec::new();
        for entry in listing {
            // On Windows, a listing already contains size, dates and attributes; neither
            // `metadata` nor `file_type` touches the disk again.
            let (entry, metadata) = match entry.and_then(|e| e.metadata().map(|m| (e, m))) {
                Ok(found) => found,
                Err(error) => {
                    self.report(&folder.path, &error);
                    break;
                }
            };
            name::push_utf16(&mut names, entry.file_name().encode_wide());
            let attributes = metadata.file_attributes();
            let flags = flags_of(attributes);
            let mut entry_key = Key { number: 0, sequence: 0 };
            if flags & flag::DIR != 0 {
                entry_key.number = self.next_dir.fetch_add(1, Relaxed);
                if may_enter(attributes, metadata.is_symlink() && !self.follows_links) {
                    let path = inside(&folder.path, entry.file_name());
                    children.push((rows.len(), Folder { path, dates: dates(&metadata), around: Some(folder.clone()) }));
                }
            }
            rows.push(Row {
                name_end: names.len(),
                key: entry_key,
                size: if flags & flag::DIR != 0 { 0 } else { metadata.file_size() },
                modified: filetime_to_unix(metadata.last_write_time()),
                flags,
            });
        }
        let outdated = outdated(&names, &rows);
        for (at, child) in children.into_iter().filter(|(at, _)| !outdated.contains(at)) {
            if child.is_inside_itself() {
                self.report(&child.path, &io::Error::other("this folder is inside itself"));
            } else {
                let key = rows[at].key;
                scope.spawn(move |scope| self.visit(scope, Arc::new(child), key));
            }
        }
        let mut builder = self.builder.lock().unwrap_or_else(|e| e.into_inner());
        for (at, row) in rows.iter().enumerate().filter(|(at, _)| !outdated.contains(at)) {
            let new = NewEntry {
                name: name_of(&names, &rows, at),
                parent: key,
                key: row.key,
                size: row.size,
                modified: row.modified,
                flags: row.flags,
                security: 0,
            };
            if builder.push(new).is_err() {
                drop(builder);
                return self.report(&folder.path, &io::Error::other("the index is full"));
            }
        }
        drop(builder);
        self.progress.entries.fetch_add((rows.len() - outdated.len()) as u64, Relaxed);
    }

    fn report(&self, folder: &Path, error: &io::Error) {
        let path = folder.to_string_lossy();
        let path = match path.strip_prefix(r"\\?\UNC\") {
            Some(share) => format!(r"\\{share}"),
            None => path.strip_prefix(r"\\?\").unwrap_or(&path).to_string(),
        };
        self.unreadable.lock().unwrap_or_else(|e| e.into_inner()).push(Unreadable { path, reason: explain(error), record: None });
    }
}

fn name_of<'a>(names: &'a [u8], rows: &[Row], at: usize) -> &'a [u8] {
    &names[at.checked_sub(1).map_or(0, |before| rows[before].name_end)..rows[at].name_end]
}

/// The rows whose name comes once more further down. A long listing is made in several steps, and on
/// FAT32 and exFAT, where it is not sorted, something that is deleted and made again in between can turn
/// up at its old place and at its new one.
fn outdated(names: &[u8], rows: &[Row]) -> HashSet<usize> {
    let name = |at| name_of(names, rows, at);
    let is_before = |one: &[u8], other: &[u8]| one.iter().map(u8::to_ascii_uppercase).lt(other.iter().map(u8::to_ascii_uppercase));
    // NTFS sorts nearly all folders like this, and then there is nothing to look for.
    if (1..rows.len()).all(|at| is_before(name(at - 1), name(at))) {
        return HashSet::new();
    }
    let mut later = HashSet::with_capacity(rows.len());
    (0..rows.len()).rev().filter(|at| !later.insert(name(*at))).collect()
}

/// Whether to look at what is in a folder. What is behind a link has a place of its own, and links
/// could lead round in circles. Looking into some folders would download their contents.
pub(crate) fn may_enter(attributes: u32, is_link: bool) -> bool {
    attributes & 0x10 != 0 && !is_link && attributes & RECALL_ON_OPEN == 0
}

/// What the index keeps of the attributes of a file or folder.
pub(crate) fn flags_of(attributes: u32) -> u8 {
    let kept = [(0x2, flag::HIDDEN), (0x4, flag::SYSTEM), (0x10, flag::DIR), (0x400, flag::REPARSE)];
    kept.iter().filter(|(bit, _)| attributes & bit != 0).fold(0, |flags, (_, value)| flags | value)
}

/// The form of a path that Windows takes literally, without its usual limit of 260 characters
/// and without dropping trailing dots and spaces.
pub fn verbatim(path: &str) -> PathBuf {
    if path.starts_with(r"\\?\") {
        path.into()
    } else if let Some(share) = path.strip_prefix(r"\\") {
        format!(r"\\?\UNC\{share}").into()
    } else {
        format!(r"\\?\{path}").into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    struct Sample(PathBuf);

    impl Sample {
        fn new(name: &str) -> Self {
            let path = verbatim(std::env::temp_dir().to_str().unwrap()).join(format!("rustyseek-scan-{}-{name}", std::process::id()));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }

        fn scan(&self) -> VolumeIndex {
            let mount = format!("{}\\", self.0.display());
            let meta = VolumeMeta::new("test", mount.clone(), "NTFS", Source::Mft, 0);
            scan(&mount, meta, 8, &Progress::default())
        }

        fn below(&self, index: &VolumeIndex) -> Vec<String> {
            let mount = index.meta.mount.len();
            let mut all: Vec<String> = (1..index.len() as u32).map(|e| name::display(&index.path(e)[mount..]).into_owned()).collect();
            all.sort();
            all
        }
    }

    impl Drop for Sample {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    /// FAT32 and exFAT list what is in a folder by its place in there. Something that is deleted and made
    /// again can get a place further down, and then it is found twice.
    #[test]
    fn what_is_made_again_meanwhile_is_listed_once() {
        let folder = Sample::new("again");
        let path = |number: usize| folder.0.join(format!("made again and again {number}"));
        let make = |number: usize| if number.is_multiple_of(8) { fs::create_dir(path(number)) } else { fs::write(path(number), b"") };
        let drop = |number: usize| if number.is_multiple_of(8) { fs::remove_dir(path(number)) } else { fs::remove_file(path(number)) };
        (0..200).for_each(|number| make(number).unwrap());
        let is_done = std::sync::atomic::AtomicBool::new(false);
        let twice: Vec<String> = std::thread::scope(|scope| {
            scope.spawn(|| {
                for number in (0..200).cycle().take_while(|_| !is_done.load(Relaxed)) {
                    // Each one gets the place of the other. Windows may refuse while somebody looks at them.
                    let other = (number + 97) % 200;
                    let _ = (drop(number), drop(other), make(other), make(number));
                }
            });
            let started = std::time::Instant::now();
            let mut twice = Vec::new();
            while started.elapsed().as_millis() < 500 {
                let names = folder.below(&folder.scan());
                twice.extend(names.windows(2).filter(|pair| pair[0] == pair[1]).map(|pair| pair[0].clone()));
            }
            is_done.store(true, Relaxed);
            twice
        });
        assert!(twice.is_empty(), "{} times something was listed twice, first {}", twice.len(), twice[0]);
    }

    #[test]
    fn finds_everything_with_its_properties() {
        let folder = Sample::new("tree");
        fs::create_dir_all(folder.0.join("Документы").join("2024")).unwrap();
        fs::write(folder.0.join("Документы").join("отчёт.txt"), [0; 1234]).unwrap();
        fs::write(folder.0.join("hidden.txt"), b"x").unwrap();
        let plain = folder.0.join("hidden.txt").display().to_string().replace(r"\\?\", "");
        assert!(Command::new("attrib").args(["+h", &plain]).status().unwrap().success());
        let index = folder.scan();
        assert_eq!(folder.below(&index), ["hidden.txt", "Документы", "Документы\\2024", "Документы\\отчёт.txt"]);
        let find = |wanted: &str| (0..index.len() as u32).find(|e| index.name(*e) == wanted.as_bytes()).unwrap();
        assert_eq!(index.size(find("отчёт.txt")), 1234);
        assert_eq!(index.flags(find("hidden.txt")), flag::HIDDEN);
        assert!(index.is_dir(find("2024")));
        let age = crate::unix_now() - index.modified(find("отчёт.txt")) as i64;
        assert!((0..120).contains(&age), "{age}");
        assert!(index.meta.unreadable.is_empty());
        assert_eq!(index.meta.source, Source::Folders);
    }

    #[test]
    fn very_long_paths_and_awkward_names() {
        let folder = Sample::new("long");
        let mut deep = folder.0.clone();
        for level in 0..12 {
            deep.push(format!("level {level} {}", "x".repeat(40)));
        }
        fs::create_dir_all(&deep).unwrap();
        fs::write(deep.join("trailing dot."), b"1").unwrap();
        let index = folder.scan();
        assert_eq!(index.len() - 1, 13);
        assert!((0..index.len() as u32).any(|e| index.name(e) == b"trailing dot." && index.path(e).len() > 500));
    }

    #[test]
    fn junctions_are_listed_but_not_followed() {
        let folder = Sample::new("junction");
        fs::create_dir(folder.0.join("real")).unwrap();
        fs::write(folder.0.join("real").join("file.txt"), b"1").unwrap();
        let plain = |name: &str| folder.0.join(name).display().to_string().replace(r"\\?\", "");
        // A junction to the folder that contains it.
        let made = Command::new("cmd").args(["/c", "mklink", "/J", &plain("loop"), &plain("")]).output().unwrap();
        assert!(made.status.success());
        let index = folder.scan();
        assert_eq!(folder.below(&index), ["loop", "real", "real\\file.txt"]);
        let link = (0..index.len() as u32).find(|e| index.name(*e) == b"loop").unwrap();
        assert_eq!(index.flags(link), flag::DIR | flag::REPARSE);
        fs::remove_dir(folder.0.join("loop")).unwrap();
    }

    #[test]
    fn unreadable_folders_are_reported() {
        let folder = Sample::new("missing");
        let gone = Sample(folder.0.join("gone"));
        let index = gone.scan();
        assert_eq!(index.len(), 1);
        assert_eq!(index.meta.unreadable.len(), 1);
        assert_eq!(index.meta.unreadable[0].reason, "not found");
        assert!(!index.meta.unreadable[0].path.starts_with(r"\\?\"));
    }

    #[test]
    fn verbatim_paths() {
        assert_eq!(verbatim(r"C:\"), Path::new(r"\\?\C:\"));
        assert_eq!(verbatim(r"\\server\share\"), Path::new(r"\\?\UNC\server\share\"));
        assert_eq!(verbatim(r"\\?\C:\x"), Path::new(r"\\?\C:\x"));
    }

    #[test]
    fn a_folder_inside_itself_is_not_entered_again() {
        let folder = Sample::new("circle");
        fs::create_dir(folder.0.join("other")).unwrap();
        fs::write(folder.0.join("other").join("file.txt"), b"1").unwrap();
        let plain = |name: &str| folder.0.join(name).display().to_string().replace(r"\\?\", "");
        // Two ways back to the beginning. Each path through them could go on for ever.
        for link in ["loop", r"other\back"] {
            assert!(Command::new("cmd").args(["/c", "mklink", "/J", &plain(link), &plain("")]).output().unwrap().status.success());
        }
        let mount = format!("{}\\", folder.0.display());
        let meta = VolumeMeta::new("test", mount.clone(), "NTFS", Source::Mft, 0);
        let index = run(None, folder.0.clone(), meta, &Progress::default(), true);
        for link in ["loop", r"other\back"] {
            fs::remove_dir(folder.0.join(link)).unwrap();
        }
        let below = folder.below(&index);
        assert!(below.len() < 40 && below.contains(&r"loop\other\back\other".to_string()), "{below:?}");
        assert!(index.meta.unreadable.iter().any(|item| item.path.ends_with(r"\loop\loop")), "{:?}", index.meta.unreadable);
        assert!(index.meta.unreadable.iter().all(|item| item.reason == "this folder is inside itself"));
    }

    #[test]
    fn thousands_of_folders_inside_each_other_do_no_harm() {
        let new = |around| Folder { path: "x".into(), dates: (0, 0), around };
        let mut folder = new(None);
        for _ in 0..1_000_000 {
            folder = new(Some(Arc::new(folder)));
        }
        drop(folder);
    }

    #[test]
    fn whatever_its_name_a_folder_stays_inside_the_other() {
        assert_eq!(inside(Path::new(r"\\?\D:\"), "music"), Path::new(r"\\?\D:\music"));
        for name in ["C:", r"\", "C:\\Windows", "a "] {
            let path = inside(Path::new(r"\\?\D:\music"), name);
            assert_eq!(path.as_os_str().to_str().unwrap(), format!("\\\\?\\D:\\music\\{name}"));
        }
    }
}
