//! Follows a drive by watching all of its folders. This works on every file system and needs no
//! administrator rights, but tells nothing about the time before it began, so the drive has to be
//! scanned each time.

use std::io;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError, mpsc};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use rustyseek_win::{Event, FolderWatch, News, explain, wait};

use super::names::Updater;
use super::{Context, End, Pace, Phase, Shared};

/// How many bytes of news Windows keeps while nobody is asking: many thousands of them.
const ROOM: usize = 1 << 20;

/// If news were lost, the drive is scanned again once it has been quiet for this long,
const QUIET: Duration = Duration::from_millis(if cfg!(test) { 200 } else { 5_000 });
/// or after this time at the latest.
const PATIENCE: Duration = Duration::from_secs(60);

/// Right after all folders have been listed, Windows can be so busy recording that they were
/// accessed that creating a file takes many seconds. So the index is saved a little later.
pub(super) const SAVE_AFTER: Duration = Duration::from_millis(if cfg!(test) { 300 } else { 60_000 });

/// Collects news on a thread of its own, so that Windows never has to keep many.
pub(super) struct Watch {
    root: PathBuf,
    queue: Arc<Queue>,
    thread: Option<JoinHandle<()>>,
}

struct Queue {
    waiting: Mutex<Waiting>,
    /// Set when there is something in `waiting`.
    filled: Event,
    stop: Event,
}

#[derive(Default)]
struct Waiting {
    news: Vec<News>,
    /// There was more than Windows could keep.
    has_gap: bool,
    failure: Option<io::Error>,
}

impl Watch {
    pub fn start(root: PathBuf) -> io::Result<Self> {
        Self::with_room(root, ROOM)
    }

    fn with_room(root: PathBuf, room: usize) -> io::Result<Self> {
        let queue = Arc::new(Queue { waiting: Mutex::default(), filled: Event::new()?, stop: Event::new()? });
        let (report, started) = mpsc::channel();
        let thread = std::thread::Builder::new().name("folder news".into()).spawn({
            let (queue, root) = (queue.clone(), root.clone());
            // Windows cancels a request when the thread that made it ends, so one thread makes all.
            move || {
                let begin = || {
                    let mut folder = FolderWatch::new(&root, room)?;
                    folder.ask().map(|()| folder)
                };
                match begin() {
                    Ok(folder) => {
                        let _ = report.send(Ok(()));
                        queue.collect(folder);
                    }
                    Err(error) => drop(report.send(Err(error))),
                }
            }
        })?;
        let watch = Self { root, queue, thread: Some(thread) };
        started.recv().unwrap_or(Err(io::ErrorKind::BrokenPipe.into())).map(|()| watch)
    }

    fn take(&self) -> Waiting {
        self.queue.filled.reset();
        std::mem::take(&mut self.queue.waiting.lock().unwrap_or_else(PoisonError::into_inner))
    }
}

impl Drop for Watch {
    fn drop(&mut self) {
        self.queue.stop.set();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl Queue {
    fn collect(&self, mut folder: FolderWatch) {
        while let Ok(Some(1)) = wait(&[&self.stop, folder.event()], None) {
            let result = folder.news().and_then(|news| folder.ask().map(|()| news));
            let has_failed = result.is_err();
            {
                let mut waiting = self.waiting.lock().unwrap_or_else(PoisonError::into_inner);
                match result {
                    Ok(news) => {
                        waiting.has_gap |= news.is_empty();
                        waiting.news.extend(news);
                    }
                    Err(error) => waiting.failure = Some(error),
                }
            }
            self.filled.set();
            if has_failed {
                return;
            }
        }
    }
}

/// Keeps an index up to date until something ends it. `watch` must have begun before the index was
/// made. If news are lost, this goes on for a while without them, but at least until
/// `rests_until`.
pub(super) fn follow(watch: &Watch, index: &Shared, rests_until: Instant, context: &Context) -> End {
    const LOST: &str = "more has changed at once than Windows could report";
    let mut updater = Updater::new(watch.root.clone());
    let mut lost_at: Option<Instant> = None;
    let mut is_current = false;
    let mut pace = Pace::new();
    let mut save_at = Some(Instant::now() + SAVE_AFTER);
    loop {
        let looked_at = crate::unix_now();
        let waiting = watch.take();
        if waiting.has_gap && lost_at.is_none() {
            lost_at = Some(Instant::now());
            (context.set_phase)(Phase::CatchingUp);
        }
        let is_quiet = waiting.news.is_empty();
        if !is_quiet {
            let started = Instant::now();
            let mut log = context.log();
            updater.note(index, &waiting.news, &mut log);
            if updater.update(index, &mut log).is_err() {
                return End::Behind("the index was full".into());
            }
            pace.updated(started.elapsed());
            context.report(log, started.elapsed());
        }
        if let Some(error) = waiting.failure {
            return End::Failed(explain(&error));
        }
        if lost_at.is_none() {
            index.has_all_until(looked_at);
        }
        if is_quiet && !is_current && lost_at.is_none() {
            is_current = true;
            context.is_current(index);
        }
        index.tidy();
        if save_at.is_some_and(|at| Instant::now() >= at) {
            save_at = None;
            context.save(index);
        }

        let may_scan = Instant::now() >= rests_until;
        let mut events = context.interruptions();
        events.push(&watch.queue.filled);
        let limit = match lost_at {
            Some(_) => Some(QUIET),
            None if is_current => save_at.map(|at| at.saturating_duration_since(Instant::now())),
            None => Some(Duration::ZERO),
        };
        match wait(&events, limit) {
            Ok(Some(first)) if first + 1 == events.len() => {
                if let Some(end) = context.interruption(pace.rest()) {
                    return end;
                }
            }
            Ok(Some(_)) => {
                if let Some(end) = context.interruption(Duration::ZERO) {
                    return end;
                }
            }
            Ok(None) if may_scan && lost_at.is_some() => return End::Behind(LOST.into()),
            Ok(None) => {}
            Err(error) => return End::Failed(explain(&error)),
        }
        if may_scan && lost_at.is_some_and(|since| since.elapsed() > PATIENCE) {
            return End::Behind(LOST.into());
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;
    use std::fs;
    use std::path::Path;
    use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

    use rustyseek_core::synth::Random;
    use rustyseek_core::{Source, Track, VolumeIndex, VolumeMeta, name};

    use super::*;
    use crate::Progress;
    use crate::folders::{scan, verbatim};
    use crate::live::Log;
    use crate::live::fake::check_log;

    struct Folder(PathBuf);

    impl Folder {
        fn new(name: &str) -> Self {
            let path = verbatim(std::env::temp_dir().to_str().unwrap()).join(format!("rustyseek-watch-{}-{name}", std::process::id()));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }

        fn index(&self) -> VolumeIndex {
            let meta = VolumeMeta::new("test", "X:\\", "NTFS", Source::Folders, 0);
            scan(self.0.to_str().unwrap(), meta, 4, &Progress::default())
        }
    }

    impl Drop for Folder {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    /// Dates of folders are left out: NTFS updates what a listing says about them only later.
    fn listing(index: &VolumeIndex) -> Vec<String> {
        let line = |entry| {
            let path = name::display(&index.path(entry)).into_owned();
            let modified = if index.is_dir(entry) { 0 } else { index.modified(entry) };
            format!("{path} {} bytes, {modified}, {}", index.size(entry), index.flags(entry))
        };
        let mut lines: Vec<String> = index.entries().map(line).collect();
        lines.sort();
        lines
    }

    fn compare(index: &VolumeIndex, folder: &Folder, context: &str) {
        let (is, should) = (listing(index), listing(&folder.index()));
        is.iter().filter(|line| !should.contains(line)).for_each(|line| println!("wrong:   {line}"));
        should.iter().filter(|line| !is.contains(line)).for_each(|line| println!("missing: {line}"));
        is.windows(2).filter(|pair| pair[0] == pair[1]).for_each(|pair| println!("twice:   {}", pair[0]));
        assert!(is == should, "{context}: the index differs from the folder");
    }

    fn paths(index: &Shared) -> HashSet<String> {
        index.read(|index| index.entries().map(|entry| name::display(&index.path(entry)).into_owned()).collect())
    }

    /// Applies news until a file made just now is in the index, and so everything before it is.
    fn catch_up(watch: &Watch, updater: &mut Updater, index: &Shared, round: usize) {
        let marker = format!("marker {round}");
        fs::write(watch.root.join(&marker), b"").unwrap();
        let started = Instant::now();
        let before = paths(index);
        let mut log = Log::detailed();
        while !index.read(|index| index.entries().any(|entry| index.name(entry) == marker.as_bytes())) {
            assert!(started.elapsed() < Duration::from_secs(20), "the marker never appeared");
            wait(&[&watch.queue.filled], Some(Duration::from_secs(1))).unwrap();
            let waiting = watch.take();
            assert!(!waiting.has_gap && waiting.failure.is_none());
            updater.note(index, &waiting.news, &mut log);
            updater.update(index, &mut log).unwrap();
        }
        check_log(&log.lines.unwrap(), &before, &paths(index));
    }

    /// The same path by the short 8.3 names, as far as Windows has made some.
    fn short(root: &Path, path: &Path) -> PathBuf {
        let mut short = root.to_path_buf();
        for part in path.strip_prefix(root).unwrap() {
            let part = part.to_str().unwrap();
            let (base, extension) = part.rsplit_once('.').unwrap_or((part, ""));
            let letters = |text: &str, most: usize| text.to_uppercase().replace([' ', '.'], "").chars().take(most).collect::<String>();
            let dot = if extension.is_empty() { "" } else { "." };
            let guess = |number| format!("{}~{number}{dot}{}", letters(base, 6), letters(extension, 3));
            let is_right = |name: &String| {
                rustyseek_win::find(&short.join(name)).unwrap().is_some_and(|found| String::from_utf16(&found.name).unwrap() == part)
            };
            let name = (1..=4).map(guess).find(is_right);
            short.push(name.as_deref().unwrap_or(part));
        }
        short
    }

    /// Finds everything below a folder.
    fn find_all(folder: &Path, folders: &mut Vec<PathBuf>, files: &mut Vec<PathBuf>) {
        for entry in fs::read_dir(folder).unwrap() {
            let (kind, path) = entry.map(|entry| (entry.file_type().unwrap(), entry.path())).unwrap();
            if kind.is_dir() {
                find_all(&path, folders, files);
                folders.push(path);
            } else {
                files.push(path);
            }
        }
    }

    fn change(root: &Path, random: &mut Random, number: usize) {
        let (mut folders, mut files) = (vec![root.into()], Vec::new());
        find_all(root, &mut folders, &mut files);
        let folder = folders[random.below(folders.len())].clone();
        // Few names, so that some replace others.
        let name =
            format!("{} {}", random.pick(&["Отчёт", "a", "B", "x.txt"]), if random.below(3) == 0 { random.below(4) } else { number });
        let file = files.get(random.below(files.len().max(1)));
        // Programs may use short names, and then Windows reports them.
        let mut named = |path: &Path| if random.below(3) == 0 { short(root, path) } else { path.to_path_buf() };
        let (new, folder, file) = (named(&folder).join(name), named(&folder), file.map(|file| named(file)));
        let file = file.as_ref();
        let _ = match (random.below(12), file) {
            (0..=2, _) => fs::write(&new, vec![b'x'; random.below(5_000)]),
            (3..=4, _) => fs::create_dir(&new),
            (5, Some(file)) => fs::remove_file(file),
            (6, Some(file)) => fs::rename(file, &new),
            (7, Some(file)) => fs::write(file, vec![b'y'; random.below(9_000)]),
            (8, _) if folder != root => {
                fs::rename(&folder, folders[random.below(folders.len())].join("moved").with_extension(number.to_string()))
            }
            (9, _) if folder != root && random.below(2) == 0 => fs::remove_dir_all(&folder),
            (10, _) if folder != root => {
                // The name is used again at once.
                fs::rename(&folder, root.join(format!("old {number}")))
                    .and_then(|()| fs::create_dir(&folder))
                    .and_then(|()| fs::write(folder.join("new"), b"1"))
            }
            (11, _) => {
                fs::create_dir_all(new.join("deep").join("er")).and_then(|()| fs::write(new.join("deep").join("er").join("f"), b"12"))
            }
            _ => Ok(()),
        };
    }

    fn follow_random_changes(seed: u64) {
        let folder = Folder::new(&format!("random-{seed}"));
        let mut random = Random::new(seed);
        (0..60).for_each(|number| change(&folder.0, &mut random, number));
        let watch = Watch::start(folder.0.clone()).unwrap();
        // Some of this happens before the scan and is reported all the same.
        (60..80).for_each(|number| change(&folder.0, &mut random, number));
        let mut index = folder.index();
        index.track(Track::Names);
        let index = Shared::new(index);
        let mut updater = Updater::new(folder.0.clone());
        for round in 0..8 {
            let first = 100 + round * 100;
            (first..first + random.below(60)).for_each(|number| change(&folder.0, &mut random, number));
            if random.below(2) == 0 {
                catch_up(&watch, &mut updater, &index, round);
                compare(&index.lock(), &folder, &format!("seed {seed}, round {round}"));
            }
        }
        catch_up(&watch, &mut updater, &index, 99);
        compare(&index.lock(), &folder, &format!("seed {seed}, at the end"));
    }

    /// Programs may use the short 8.3 names, and then Windows reports them.
    #[test]
    fn short_names_are_understood() {
        let folder = Folder::new("short");
        let top = folder.0.join("a folder with a long name");
        fs::create_dir_all(top.join("one more long name")).unwrap();
        for name in ["changed by its short name.txt", "removed by its short name.txt", "renamed by its short name.txt"] {
            fs::write(top.join(name), b"1").unwrap();
        }
        fs::write(top.join("one more long name").join("a file in there.txt"), b"1").unwrap();
        let by_short_names = short(&folder.0, &top);
        if by_short_names == top {
            println!("not tested, because this drive has no short names");
            return;
        }
        let watch = Watch::start(folder.0.clone()).unwrap();
        let mut index = folder.index();
        index.track(Track::Names);
        let index = Shared::new(index);
        let mut updater = Updater::new(folder.0.clone());
        type Step<'a> = (&'a str, &'a dyn Fn(&Path));
        let steps: [Step; 9] = [
            ("created", &|top| fs::write(top.join("created in the folder.txt"), b"1").unwrap()),
            ("changed", &|top| fs::write(short(&folder.0, &top.join("changed by its short name.txt")), b"123").unwrap()),
            ("removed", &|top| fs::remove_file(short(&folder.0, &top.join("removed by its short name.txt"))).unwrap()),
            ("renamed", &|top| {
                fs::rename(short(&folder.0, &top.join("renamed by its short name.txt")), top.join("a new long name.txt")).unwrap();
            }),
            ("a folder replaced", &|top| {
                let old = short(&folder.0, &top.join("one more long name"));
                fs::rename(old, top.join("moved by its short name")).unwrap();
                fs::create_dir(top.join("one more long name")).unwrap();
                fs::write(top.join("one more long name").join("new"), b"1").unwrap();
            }),
            ("a short name used by the next file", &|top| {
                fs::remove_file(short(&folder.0, &top.join("created in the folder.txt"))).unwrap();
                fs::write(top.join("created in the folder later.txt"), b"1").unwrap();
            }),
            ("a short name used by the next folder", &|top| {
                fs::remove_file(short(&folder.0, &top.join("one more long name").join("new"))).unwrap();
                fs::remove_dir(short(&folder.0, &top.join("one more long name"))).unwrap();
                fs::rename(top.join("moved by its short name"), top.join("one more folder")).unwrap();
            }),
            ("a folder removed", &|top| fs::remove_dir_all(short(&folder.0, &top.join("one more folder"))).unwrap()),
            ("everything removed", &|top| fs::remove_dir_all(top).unwrap()),
        ];
        for (round, (what, step)) in steps.into_iter().enumerate() {
            step(&by_short_names);
            catch_up(&watch, &mut updater, &index, round);
            compare(&index.lock(), &folder, what);
        }
    }

    #[test]
    fn lost_news_lead_to_another_scan_but_not_too_soon() {
        let folder = Folder::new("lost");
        let watch = Watch::start(folder.0.clone()).unwrap();
        let mut index = folder.index();
        index.track(Track::Names);
        let (index, stop) = (Shared::new(index), Event::new().unwrap());
        let phases = Mutex::new(Vec::new());
        let has = |name: &str| index.read(|index| index.entries().any(|entry| index.name(entry) == name.as_bytes()));
        let wait_for = |condition: &dyn Fn() -> bool| {
            let started = Instant::now();
            while !condition() {
                assert!(started.elapsed() < Duration::from_secs(20));
                std::thread::sleep(Duration::from_millis(2));
            }
        };
        let (started, rest) = (Instant::now(), Duration::from_millis(800));
        std::thread::scope(|scope| {
            let follower = scope.spawn(|| {
                let set_phase = |phase| phases.lock().unwrap().push(matches!(phase, Phase::Current));
                let context =
                    Context { stop: &stop, release: None, file: None, is_detailed: false, set_phase: &set_phase, notify: &|_| {} };
                (follow(&watch, &index, started + rest, &context), started.elapsed())
            });
            wait_for(&|| phases.lock().unwrap().contains(&true));
            assert!(index.current_at() > 0);
            index.current_at.store(0, Relaxed);
            watch.queue.waiting.lock().unwrap().has_gap = true;
            watch.queue.filled.set();
            // Other news still count.
            fs::write(folder.0.join("later"), b"").unwrap();
            wait_for(&|| has("later"));
            let (end, elapsed) = follower.join().unwrap();
            assert!(matches!(end, End::Behind(_)));
            assert_eq!(index.current_at(), 0, "it claims to know what has happened meanwhile");
            assert!(elapsed >= rest, "{elapsed:?}");
            assert_eq!(*phases.lock().unwrap(), [true, false]);
        });
    }

    /// Whatever is behind a link has its own place, and a link can lead round in circles.
    #[test]
    fn links_to_folders_are_not_entered() {
        let folder = Folder::new("links");
        fs::create_dir_all(folder.0.join("real").join("deep")).unwrap();
        fs::write(folder.0.join("real").join("deep").join("file"), b"1").unwrap();
        let watch = Watch::start(folder.0.clone()).unwrap();
        let mut index = folder.index();
        index.track(Track::Names);
        let index = Shared::new(index);
        let mut updater = Updater::new(folder.0.clone());
        fs::create_dir(folder.0.join("new")).unwrap();
        for (round, link) in ["circle", r"new\link"].into_iter().enumerate() {
            let [link, target] = [folder.0.join(link), folder.0.clone()].map(|path| path.to_str().unwrap().replace(r"\\?\", ""));
            let made = std::process::Command::new("cmd").args(["/c", "mklink", "/J", &link, &target]).output().unwrap();
            assert!(made.status.success(), "{made:?}");
            catch_up(&watch, &mut updater, &index, round);
            compare(&index.lock(), &folder, &link);
        }
        // Three real ones, "new", two links and two markers.
        assert_eq!(index.read(|index| index.entries().count()), 8);
    }

    #[test]
    fn folders_that_cannot_be_read_are_listed_as_long_as_they_are_there() {
        let folder = Folder::new("closed");
        let mount = format!("{}\\", folder.0.to_str().unwrap().replace(r"\\?\", ""));
        let meta = VolumeMeta::new("test", &mount, "NTFS", Source::Folders, 0);
        let watch = Watch::start(folder.0.clone()).unwrap();
        let mut index = scan(folder.0.to_str().unwrap(), meta, 4, &Progress::default());
        index.track(Track::Names);
        let index = Shared::new(index);
        let mut updater = Updater::new(folder.0.clone());
        let mut round = 0;
        let mut unreadable = || {
            round += 1;
            catch_up(&watch, &mut updater, &index, round);
            let path = |item: &rustyseek_core::Unreadable| item.path.replace(&mount, "");
            index.read(|index| index.meta.unreadable.iter().map(path).collect::<Vec<_>>())
        };
        // Nobody may list what is in the folder.
        let set_access = |name: &str, change: [&str; 2]| {
            let path = format!("{mount}{name}");
            let done = std::process::Command::new("icacls").arg(path).args(change).output().unwrap();
            assert!(done.status.success(), "{done:?}");
        };
        fs::create_dir_all(folder.0.join("new").join("closed")).unwrap();
        fs::create_dir_all(folder.0.join("new").join("open")).unwrap();
        set_access(r"new\closed", ["/deny", "*S-1-1-0:(RD)"]);
        let first = unreadable();
        fs::rename(folder.0.join("new"), folder.0.join("moved")).unwrap();
        let second = unreadable();
        set_access(r"moved\closed", ["/remove:d", "*S-1-1-0"]);
        fs::remove_dir_all(folder.0.join("moved")).unwrap();
        assert_eq!((first, second, unreadable()), (vec![r"new\closed".into()], vec![r"moved\closed".into()], vec![]));
    }

    #[test]
    fn many_changes_in_one_folder() {
        let folder = Folder::new("many");
        (0..300).for_each(|number| fs::write(folder.0.join(format!("old {number}")), b"1").unwrap());
        let watch = Watch::start(folder.0.clone()).unwrap();
        let mut index = folder.index();
        index.track(Track::Names);
        let index = Shared::new(index);
        let mut updater = Updater::new(folder.0.clone());
        for number in 0..300 {
            let old = folder.0.join(format!("old {number}"));
            match number % 4 {
                0 => fs::remove_file(old).unwrap(),
                1 => fs::rename(old, folder.0.join(format!("moved {number}"))).unwrap(),
                2 => fs::write(old, b"longer").unwrap(),
                _ => fs::write(folder.0.join(format!("new {number}")), b"12").unwrap(),
            }
        }
        catch_up(&watch, &mut updater, &index, 0);
        compare(&index.lock(), &folder, "at the end");
    }

    #[test]
    fn news_that_do_not_fit_are_noticed() {
        let folder = Folder::new("small");
        let watch = Watch::with_room(folder.0.clone(), 8).unwrap();
        fs::write(folder.0.join("a file"), b"1").unwrap();
        assert_eq!(wait(&[&watch.queue.filled], Some(Duration::from_secs(20))).unwrap(), Some(0));
        let waiting = watch.take();
        assert!(waiting.has_gap && waiting.news.is_empty() && waiting.failure.is_none());
    }

    /// Runs one test for each seed, several at a time.
    fn follow_all(seeds: std::ops::Range<u64>) {
        let next = AtomicU64::new(seeds.start);
        let threads = std::thread::available_parallelism().map_or(4, |threads| threads.get() / 2);
        std::thread::scope(|scope| {
            for _ in 0..threads {
                scope.spawn(|| {
                    while let Some(seed) = Some(next.fetch_add(1, Relaxed)).filter(|seed| seeds.contains(seed)) {
                        follow_random_changes(seed);
                    }
                });
            }
        });
    }

    #[test]
    fn real_folders_are_followed() {
        follow_all(0..12);
    }

    #[test]
    #[ignore = "takes about a minute"]
    fn hundreds_of_real_folders_are_followed() {
        // Another number gives other changes.
        let first = std::env::var("RUSTYSEEK_SEED").map_or(1_000, |seed| seed.parse().unwrap());
        follow_all(first..first + 300);
    }
}
