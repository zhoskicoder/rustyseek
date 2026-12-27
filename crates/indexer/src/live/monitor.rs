//! Looks after all drives: starts following those that appear, and stops with those that go.

use std::io;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError, RwLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use rustyseek_core::store::{self, LoadError};
use rustyseek_core::{Catalog, Source, Track, VolumeIndex};
use rustyseek_win::{DriveWatch, Event, Kind, Place, ReleaseWatch, Volume, explain, wait};

use super::watch::{self, Watch};
use super::{Context, End, Notice, Shared, journal};
use crate::folders::verbatim;
use crate::{Progress, scan_folders, scan_ntfs};

/// How often to look for drives that come and go without Windows announcing it.
const LOOK_AGAIN: Duration = Duration::from_millis(if cfg!(test) { 100 } else { 5_000 });
/// After news about drives, how long to wait before looking. Drive letters follow a moment later.
const SETTLE: [Duration; 4] =
    [Duration::from_millis(200), Duration::from_millis(500), Duration::from_millis(1_000), Duration::from_millis(2_000)];
/// How often to try an internal drive that cannot be used, which can mean waking it up.
const TRY_UNUSABLE: Duration = Duration::from_secs(60);
/// How long to stay away from a drive that Windows wanted to eject, lock or format. It can keep
/// trying for almost six seconds.
const KEEP_AWAY: Duration = Duration::from_secs(10);
/// How long to wait before trying again after an error.
const TRY_AGAIN: Duration = Duration::from_secs(10);
/// A drive rests this many times as long as its last scan took before it is scanned again.
const REST: u32 = 10;

/// Which drives to follow.
pub trait Drives: Send + Sync {
    /// Called every few seconds, so it should not touch the drives.
    fn list(&self) -> io::Result<Vec<Place>>;

    fn examine(&self, place: Place) -> Volume {
        place.examine()
    }
}

pub struct Settings {
    pub drives: Box<dyn Drives>,
    /// Where indexes are kept from one run to the next. Without it, nothing is saved.
    pub folder: Option<PathBuf>,
    /// Watch folders even where there is a change journal.
    pub folders_only: bool,
    /// Describe every change in [`Notice::Changed`].
    pub is_detailed: bool,
}

/// What is going on with a drive.
#[derive(Clone)]
pub enum Phase {
    Starting,
    Scanning(Arc<Progress>),
    /// Working through what has changed since the index was made.
    CatchingUp,
    /// The index is up to date.
    Current,
    Trouble(String),
    /// No longer being followed.
    Ended,
}

/// Why a drive is no longer followed.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Ended {
    Stopped,
    /// Windows wants to eject, lock or format it.
    Released,
    /// It is not there any more, or cannot be used.
    Missing,
}

pub struct Drive {
    pub volume: Volume,
    /// Empty until the drive has been scanned for the first time.
    index: OnceLock<Shared>,
    phase: Mutex<Phase>,
    stop: Arc<Event>,
    /// Not to be scanned before this.
    rests_until: Mutex<Instant>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Drive {
    fn new(volume: Volume) -> io::Result<Self> {
        Ok(Self {
            volume,
            index: OnceLock::new(),
            phase: Mutex::new(Phase::Starting),
            stop: Arc::new(Event::new()?),
            rests_until: Mutex::new(Instant::now()),
        })
    }

    /// The drive letter, or whatever else its paths begin with.
    pub fn mount(&self) -> &str {
        self.volume.mounts.first().map_or("", |mount| mount)
    }

    pub fn index(&self) -> Option<&Shared> {
        self.index.get()
    }

    pub fn phase(&self) -> Phase {
        lock(&self.phase).clone()
    }

    fn set_phase(&self, phase: Phase) {
        *lock(&self.phase) = phase;
    }

    fn publish(&self, index: VolumeIndex) -> &Shared {
        let mut index = Some(index);
        let shared = self.index.get_or_init(|| Shared::new(index.take().expect("used only once")));
        index.into_iter().for_each(|index| shared.replace(index));
        shared
    }

    /// Runs on a thread of its own until the drive goes or the program ends.
    fn run(&self, settings: &Settings, notify: &dyn Fn(Notice)) -> Ended {
        let file = settings.folder.as_ref().map(|folder| crate::file_for(folder, &self.volume.id));
        let set_phase = |phase| self.set_phase(phase);
        let context = |release| Context {
            stop: &self.stop,
            release,
            file: file.clone(),
            is_detailed: settings.is_detailed,
            set_phase: &set_phase,
            notify,
        };
        self.load(&context(None));

        let mut last_trouble = None;
        let ended = loop {
            let uses_journal = !settings.folders_only && self.has_journal();
            // Windows can only eject a drive on which nothing is open.
            let release = rustyseek_win::open_folder(self.mount()).and_then(|root| Ok((ReleaseWatch::new(&root)?, root))).ok();
            let end = self.follow(uses_journal, &context(release.as_ref().map(|(watch, _)| watch.wanted().clone())));
            if let Some((watch, root)) = release {
                drop(root);
                watch.done();
            }
            let why = match end {
                End::Stopped => break Ended::Stopped,
                End::Released => break Ended::Released,
                End::Behind(why) | End::Failed(why) => why,
            };
            let place = Place { id: self.volume.id.clone(), mounts: self.volume.mounts.clone(), kind: self.volume.kind };
            if settings.drives.examine(place).details.is_err() {
                break Ended::Missing;
            }
            self.set_phase(Phase::Trouble(why.clone()));
            if last_trouble.as_ref() != Some(&why) {
                notify(Notice::Trouble(why.clone()));
                last_trouble = Some(why);
            }
            if context(None).interruption(TRY_AGAIN).is_some() {
                break Ended::Stopped;
            }
        };
        if let Some(index) = self.index() {
            context(None).save(index);
        }
        if ended == Ended::Released {
            notify(Notice::Released);
        }
        self.set_phase(Phase::Ended);
        ended
    }

    /// Whether the drive keeps a change journal that can be used here. That can change at any time.
    fn has_journal(&self) -> bool {
        self.volume.details.as_ref().is_ok_and(|details| details.file_system == "NTFS")
            && rustyseek_win::open_volume(&self.volume.id).and_then(|volume| rustyseek_win::journal_info(&volume)).is_ok()
    }

    /// What was saved last time can be searched until something better is there.
    fn load(&self, context: &Context) {
        let Some(file) = &context.file else { return };
        let started = Instant::now();
        match store::load(file) {
            Ok(mut index) => {
                index.set_mount(self.mount().into());
                if index.meta.source == Source::Mft {
                    index.track(Track::Records);
                }
                let entries = index.len() - 1;
                self.publish(index).set_saved(true);
                (context.notify)(Notice::Loaded { entries, elapsed: started.elapsed() });
            }
            Err(LoadError::Io(error)) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => (context.notify)(Notice::Trouble(format!("the saved index cannot be used: {error}"))),
        }
    }

    fn follow(&self, uses_journal: bool, context: &Context) -> End {
        let mut why = match self.index() {
            None => Some("it is new".to_string()),
            Some(_) if uses_journal => None,
            Some(_) => Some("changes since the last time are unknown".to_string()),
        };
        loop {
            // Watching begins before the scan, so that nothing falls in between.
            let watch = match uses_journal {
                true => None,
                false => match Watch::start(verbatim(self.mount())) {
                    Ok(watch) => Some(watch),
                    Err(error) => return End::Failed(explain(&error)),
                },
            };
            if let Some(why) = why.take()
                && let Err(end) = self.scan(uses_journal, why, context)
            {
                return end;
            }
            let Some(index) = self.index() else { return End::Failed("it has no index".into()) };
            self.set_phase(Phase::CatchingUp);
            let rests_until = *lock(&self.rests_until);
            let end = match &watch {
                Some(watch) => watch::follow(watch, index, rests_until, context),
                None => journal::follow(&self.volume.id, index, context),
            };
            match end {
                End::Behind(reason) => why = Some(reason),
                end => return end,
            }
        }
    }

    fn scan(&self, uses_journal: bool, why: String, context: &Context) -> Result<(), End> {
        // A drive that needs this again and again should not be busy with it all the time.
        let rest = lock(&self.rests_until).saturating_duration_since(Instant::now());
        if let Some(end) = context.interruption(rest) {
            return Err(end);
        }
        (context.notify)(Notice::Scanning(why));
        let progress = Arc::new(Progress::until([&self.stop].into_iter().chain(&context.release).cloned().collect()));
        self.set_phase(Phase::Scanning(progress.clone()));
        let started = Instant::now();
        let scanned = if uses_journal { scan_ntfs(&self.volume, &progress) } else { scan_folders(&self.volume, &progress) };
        *lock(&self.rests_until) = Instant::now() + started.elapsed() * REST;
        if let Some(end) = context.interruption(Duration::ZERO) {
            return Err(end);
        }
        let mut index = scanned.map_err(End::Failed)?;
        index.track(if uses_journal { Track::Records } else { Track::Names });
        let entries = index.len() - 1;
        let index = self.publish(index);
        (context.notify)(Notice::Scanned { entries, elapsed: started.elapsed() });
        // Whoever watches the folders saves it a little later.
        if uses_journal {
            context.save(index);
        }
        Ok(())
    }
}

type Notify = dyn Fn(&str, Notice) + Send + Sync;

struct Inner {
    settings: Settings,
    notify: Box<Notify>,
    drives: RwLock<Vec<Arc<Drive>>>,
    stop: Event,
    /// Set by Windows when a drive appears or disappears.
    changed: Arc<Event>,
}

/// Follows all drives until it is dropped.
pub struct Monitor {
    inner: Arc<Inner>,
    thread: Option<JoinHandle<()>>,
}

impl Monitor {
    /// `notify` is called from the threads that follow the drives, with the name of the drive.
    pub fn start(settings: Settings, notify: impl Fn(&str, Notice) + Send + Sync + 'static) -> io::Result<Self> {
        let inner = Arc::new(Inner {
            settings,
            notify: Box::new(notify),
            drives: RwLock::default(),
            stop: Event::new()?,
            changed: Arc::new(Event::new()?),
        });
        let thread = std::thread::Builder::new().name("drives".into()).spawn({
            let inner = inner.clone();
            move || inner.run()
        })?;
        Ok(Self { inner, thread: Some(thread) })
    }

    /// The drives being followed, in the order of their names.
    pub fn drives(&self) -> Vec<Arc<Drive>> {
        self.inner.drives.read().unwrap_or_else(PoisonError::into_inner).clone()
    }

    /// Everything that can be searched at the moment. Changes wait until `action` returns.
    pub fn search<T>(&self, action: impl FnOnce(&Catalog<&VolumeIndex>) -> T) -> T {
        let drives = self.drives();
        let locks: Vec<_> = drives.iter().filter_map(|drive| Some(drive.index()?.lock())).collect();
        action(&Catalog { volumes: locks.iter().map(|lock| &**lock).collect() })
    }

    /// Saves all indexes and ends all threads.
    pub fn stop(&mut self) {
        self.inner.stop.set();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl Drop for Monitor {
    fn drop(&mut self) {
        self.stop();
    }
}

struct Running {
    drive: Arc<Drive>,
    thread: JoinHandle<Ended>,
}

#[derive(Default)]
struct Found {
    /// All drives to follow, and when each was examined.
    known: Vec<(Volume, Instant)>,
    running: Vec<Running>,
    /// Drives that Windows has just wanted back, and when to look at them again.
    avoided: Vec<(String, Instant)>,
}

impl Inner {
    fn run(self: Arc<Self>) {
        let watch = DriveWatch::new(self.changed.clone());
        let mut found = Found::default();
        let mut settling = SETTLE.iter();
        loop {
            // Without an answer from Windows, everything stays as it is.
            if let Ok(places) = self.settings.drives.list() {
                self.end_missing(&mut found, &places);
                self.examine(&mut found, places);
                self.start_new(&mut found);
                let drives = found.running.iter().map(|running| running.drive.clone()).collect();
                *self.drives.write().unwrap_or_else(PoisonError::into_inner) = drives;
            }
            let limit = settling.next().copied().unwrap_or(LOOK_AGAIN);
            let returns = found.avoided.iter().map(|(_, until)| until.saturating_duration_since(Instant::now())).min();
            match wait(&[&self.stop, &self.changed], Some(returns.map_or(limit, |returns| returns.min(limit)))) {
                Ok(Some(0)) | Err(_) => break,
                Ok(Some(_)) => {
                    self.changed.reset();
                    settling = SETTLE.iter();
                }
                Ok(None) => {}
            }
        }
        drop(watch);
        found.running.iter().for_each(|running| running.drive.stop.set());
        found.running.into_iter().for_each(|running| drop(running.thread.join()));
    }

    fn end_missing(&self, found: &mut Found, places: &[Place]) {
        for running in std::mem::take(&mut found.running) {
            let volume = &running.drive.volume;
            let is_there = places.iter().any(|place| place.id == volume.id && place.mounts.first() == volume.mounts.first());
            if is_there && !running.thread.is_finished() {
                found.running.push(running);
                continue;
            }
            running.drive.stop.set();
            let ended = running.thread.join().unwrap_or(Ended::Missing);
            if ended == Ended::Released {
                found.avoided.push((running.drive.volume.id.clone(), Instant::now() + KEEP_AWAY));
            }
            if !is_there || ended == Ended::Missing {
                (self.notify)(running.drive.mount(), Notice::Gone);
            }
        }
        // Once it is really gone, there is no reason to wait should it come back.
        found.avoided.retain(|(id, until)| Instant::now() < *until && places.iter().any(|place| place.id == *id));
    }

    /// Examining a drive can wake it up, so this happens only if it may bring something new.
    fn examine(&self, found: &mut Found, places: Vec<Place>) {
        let old = std::mem::take(&mut found.known);
        for place in places.into_iter().filter(|place| !place.mounts.is_empty()) {
            let is_left_alone =
                found.running.iter().any(|r| r.drive.volume.id == place.id) || found.avoided.iter().any(|(id, _)| *id == place.id);
            let known = old.iter().find(|(volume, _)| volume.id == place.id && volume.mounts == place.mounts).filter(|(volume, at)| {
                let interval = if matches!(place.kind, Kind::Removable | Kind::Optical) { LOOK_AGAIN } else { TRY_UNUSABLE };
                is_left_alone || volume.details.is_err() && at.elapsed() < interval
            });
            found.known.push(known.cloned().unwrap_or_else(|| (self.settings.drives.examine(place), Instant::now())));
        }
    }

    fn start_new(self: &Arc<Self>, found: &mut Found) {
        for (volume, _) in &found.known {
            let is_running = found.running.iter().any(|running| running.drive.volume.id == volume.id);
            let is_avoided = found.avoided.iter().any(|(id, _)| *id == volume.id);
            if volume.details.is_err() || is_avoided || is_running {
                continue;
            }
            let Ok(drive) = Drive::new(volume.clone()).map(Arc::new) else { continue };
            let (inner, followed) = (self.clone(), drive.clone());
            let work = move || {
                let ended = followed.run(&inner.settings, &|notice| (inner.notify)(followed.mount(), notice));
                inner.changed.set();
                ended
            };
            match std::thread::Builder::new().name(format!("drive {}", drive.mount())).spawn(work) {
                Ok(thread) => found.running.push(Running { drive, thread }),
                Err(error) => (self.notify)(drive.mount(), Notice::Trouble(explain(&error))),
            }
        }
        found.running.sort_by(|a, b| a.drive.mount().cmp(b.drive.mount()));
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::Path;

    use rustyseek_core::{Options, Query, name, time::FixedZone};
    use rustyseek_win::{Details, Device};

    use super::*;

    /// Folders that play the part of drives.
    #[derive(Clone, Default)]
    struct Folders {
        places: Arc<Mutex<Vec<Place>>>,
        /// The drives that were examined, in this order.
        examined: Arc<Mutex<Vec<String>>>,
    }

    impl Drives for Folders {
        fn list(&self) -> io::Result<Vec<Place>> {
            Ok(lock(&self.places).clone())
        }

        fn examine(&self, place: Place) -> Volume {
            lock(&self.examined).push(place.id.clone());
            let details = Details { label: "Test".into(), file_system: "exFAT".into(), size: 0, free: 0 };
            let is_there = Path::new(&place.mounts[0]).is_dir();
            Volume {
                id: place.id,
                mounts: place.mounts,
                kind: place.kind,
                device: Device::default(),
                details: if is_there { Ok(details) } else { Err("the drive is not ready".into()) },
            }
        }
    }

    struct Test {
        folder: PathBuf,
        drives: Folders,
        notices: Arc<Mutex<Vec<String>>>,
        monitor: Monitor,
    }

    impl Test {
        fn new(name: &str) -> Self {
            let folder = std::env::temp_dir().join(format!("rustyseek-monitor-{}-{name}", std::process::id()));
            let _ = fs::remove_dir_all(&folder);
            fs::create_dir_all(folder.join("saved")).unwrap();
            let (drives, notices) = (Folders::default(), Arc::new(Mutex::new(Vec::new())));
            let settings =
                Settings { drives: Box::new(drives.clone()), folder: Some(folder.join("saved")), folders_only: false, is_detailed: false };
            let monitor = Monitor::start(settings, {
                let notices = notices.clone();
                move |mount, notice| {
                    let what = format!("{notice:?}");
                    let what = what.split([' ', '(']).next().unwrap();
                    let drive = mount.trim_end_matches('\\').rsplit('\\').next().unwrap();
                    lock(&notices).push(format!("{drive}: {what}"));
                }
            })
            .unwrap();
            Self { folder, drives, notices, monitor }
        }

        fn mount(&self, name: &str) -> String {
            format!("{}\\", self.folder.join(name).display())
        }

        fn plug_in(&self, id: &str, name: &str) {
            self.plug_in_as(id, name, Kind::Removable);
        }

        fn plug_in_as(&self, id: &str, name: &str, kind: Kind) {
            lock(&self.drives.places).push(Place { id: id.into(), mounts: vec![self.mount(name)], kind });
            self.monitor.inner.changed.set();
        }

        fn unplug(&self, id: &str) {
            lock(&self.drives.places).retain(|place| place.id != id);
            self.monitor.inner.changed.set();
        }

        /// Paths of everything that is found, below the folder of this test.
        fn find(&self, text: &str) -> Vec<String> {
            let query = Query::parse(text, 0, &FixedZone(0));
            self.monitor.search(|catalog| {
                let hits = catalog.search(&query, &Options { similar: false, ..Options::default() }).hits;
                let path = |hit| name::display(&catalog.volume(hit).path(hit.entry)).into_owned();
                let mut paths: Vec<String> = hits.iter().map(path).collect();
                paths.sort();
                let start = format!("{}\\", self.folder.display());
                paths.iter().map(|path| path.strip_prefix(&start).unwrap().to_string()).collect()
            })
        }

        fn wait_for(&self, what: &str, condition: impl Fn() -> bool) {
            let started = Instant::now();
            while !condition() {
                assert!(started.elapsed() < Duration::from_secs(20), "{what} did not happen; notices: {:?}", lock(&self.notices));
                std::thread::sleep(Duration::from_millis(2));
            }
        }

        /// Waits for something to be reported, and forgets everything up to there.
        fn wait_for_notice(&self, notice: &str) -> Vec<String> {
            self.wait_for(notice, || lock(&self.notices).iter().any(|n| n == notice));
            let mut notices = lock(&self.notices);
            let end = notices.iter().position(|n| n == notice).unwrap() + 1;
            notices.drain(..end).filter(|n| !n.ends_with(": Changed")).collect()
        }
    }

    impl Drop for Test {
        fn drop(&mut self) {
            self.monitor.stop();
            let _ = fs::remove_dir_all(&self.folder);
        }
    }

    #[test]
    fn a_drive_comes_and_goes_and_comes_back_with_another_letter() {
        let test = Test::new("letters");
        fs::create_dir_all(test.folder.join(r"E\photos")).unwrap();
        fs::write(test.folder.join(r"E\photos\beach.jpg"), b"1").unwrap();
        assert_eq!(test.find("beach"), [""; 0]);

        test.plug_in("stick", "E");
        assert_eq!(test.wait_for_notice("E: Current"), ["E: Scanning", "E: Scanned", "E: Current"]);
        assert_eq!(test.find("beach"), [r"E\photos\beach.jpg"]);
        fs::write(test.folder.join(r"E\photos\forest.jpg"), b"1").unwrap();
        test.wait_for("the new file", || test.find("forest") == [r"E\photos\forest.jpg"]);

        test.unplug("stick");
        let mut notices = test.wait_for_notice("E: Gone");
        notices.dedup();
        assert_eq!(notices, ["E: Saved", "E: Gone"]);
        test.wait_for("the end", || test.monitor.drives().is_empty());
        assert_eq!(test.find("jpg"), [""; 0]);

        // Changes that nobody here could notice.
        fs::remove_file(test.folder.join(r"E\photos\beach.jpg")).unwrap();
        fs::write(test.folder.join(r"E\photos\desert.jpg"), b"1").unwrap();
        fs::rename(test.folder.join("E"), test.folder.join("F")).unwrap();
        test.plug_in("stick", "F");
        assert_eq!(test.wait_for_notice("F: Loaded"), ["F: Loaded"]);
        test.wait_for_notice("F: Current");
        assert_eq!(test.find("jpg"), [r"F\photos\desert.jpg", r"F\photos\forest.jpg"]);
    }

    #[test]
    fn an_index_is_saved_once_after_the_folders_have_been_listed() {
        let test = Test::new("saving");
        fs::create_dir(test.folder.join("E")).unwrap();
        test.plug_in("disk", "E");
        assert_eq!(test.wait_for_notice("E: Current"), ["E: Scanning", "E: Scanned", "E: Current"]);
        assert_eq!(test.wait_for_notice("E: Saved"), ["E: Saved"]);
        assert_eq!(fs::read_dir(test.folder.join("saved")).unwrap().count(), 1);
        fs::write(test.folder.join(r"E\late"), b"1").unwrap();
        test.wait_for("the new file", || test.find("late") == [r"E\late"]);
        std::thread::sleep(super::watch::SAVE_AFTER * 2);
        assert!(!lock(&test.notices).iter().any(|notice| notice == "E: Saved"));
    }

    #[test]
    fn a_drive_gets_another_letter_while_it_is_in_use() {
        let test = Test::new("letter");
        fs::create_dir(test.folder.join("E")).unwrap();
        fs::write(test.folder.join(r"E\file"), b"1").unwrap();
        test.plug_in("disk", "E");
        test.wait_for_notice("E: Current");
        // Both letters lead to the same place for a moment, as with a real drive.
        let [from, to] = ["E", "F"].map(|name| test.folder.join(name));
        assert!(std::process::Command::new("cmd").args(["/c", "mklink", "/J"]).args([&to, &from]).output().unwrap().status.success());
        lock(&test.drives.places)[0].mounts = vec![test.mount("F")];
        test.monitor.inner.changed.set();
        test.wait_for_notice("E: Gone");
        test.wait_for_notice("F: Current");
        assert_eq!(test.find("file"), [r"F\file"]);
        fs::remove_dir(to).unwrap();
    }

    #[test]
    fn a_card_is_put_into_a_reader_and_pulled_out() {
        let test = Test::new("card");
        test.plug_in("slot", "G");
        test.wait_for("a look at the slot", || !lock(&test.drives.examined).is_empty());
        std::thread::sleep(LOOK_AGAIN * 3);
        assert!(test.monitor.drives().is_empty() && lock(&test.notices).is_empty());

        fs::create_dir(test.folder.join("G")).unwrap();
        fs::write(test.folder.join(r"G\image.raw"), b"1").unwrap();
        test.wait_for_notice("G: Current");
        assert_eq!(test.find("image"), [r"G\image.raw"]);

        fs::remove_dir_all(test.folder.join("G")).unwrap();
        test.wait_for_notice("G: Gone");
        test.wait_for("the end", || test.monitor.drives().is_empty());
        assert_eq!(test.find("image"), [""; 0]);
    }

    /// Looking at a hard disk can wake it up.
    #[test]
    fn drives_are_left_alone() {
        let test = Test::new("alone");
        fs::create_dir(test.folder.join("D")).unwrap();
        test.plug_in_as("disk", "D", Kind::Fixed);
        test.plug_in_as("unusable", "X", Kind::Fixed);
        test.plug_in("empty slot", "Y");
        test.wait_for_notice("D: Current");
        let times = |id: &str| lock(&test.drives.examined).iter().filter(|examined| *examined == id).count();
        // Long enough for several looks at the list of drives.
        test.wait_for("the next looks", || times("empty slot") > 3);
        assert_eq!((times("disk"), times("unusable")), (1, 1));
    }

    #[test]
    fn a_drive_rests_between_scans() {
        let test = Test::new("rest");
        fs::create_dir(test.folder.join("D")).unwrap();
        test.plug_in("disk", "D");
        test.wait_for_notice("D: Current");
        let drive = test.monitor.drives().remove(0);
        let rest = Duration::from_millis(300);
        *lock(&drive.rests_until) = Instant::now() + rest;
        let (started, stop) = (Instant::now(), Event::new().unwrap());
        let context = Context { stop: &stop, release: None, file: None, is_detailed: false, set_phase: &|_| {}, notify: &|_| {} };
        assert!(drive.scan(false, "a test".into(), &context).is_ok());
        assert!(started.elapsed() >= rest);
        // Somebody who wants it to end does not have to wait for that.
        *lock(&drive.rests_until) = Instant::now() + Duration::from_secs(60);
        stop.set();
        assert!(matches!(drive.scan(false, "a test".into(), &context), Err(End::Stopped)));
        assert!(started.elapsed() < Duration::from_secs(20));
    }

    #[test]
    fn several_drives_are_searched_together() {
        let test = Test::new("several");
        for name in ["B", "A", "C"] {
            fs::create_dir(test.folder.join(name)).unwrap();
            fs::write(test.folder.join(name).join("notes.txt"), b"1").unwrap();
            test.plug_in(name, name);
        }
        ["A: Current", "B: Current", "C: Current"].iter().for_each(|notice| {
            test.wait_for(notice, || lock(&test.notices).iter().any(|n| n == notice));
        });
        test.wait_for("all drives", || test.find("notes").len() == 3);
        assert_eq!(test.find("notes"), [r"A\notes.txt", r"B\notes.txt", r"C\notes.txt"]);
        let mounts: Vec<String> = test.monitor.drives().iter().map(|drive| drive.mount().to_string()).collect();
        assert_eq!(mounts, ["A", "B", "C"].map(|name| test.mount(name)));
        assert!(test.monitor.drives().iter().all(|drive| matches!(drive.phase(), Phase::Current)));
    }
}
