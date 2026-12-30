//! Looks after all drives: starts following those that appear, and stops with those that go.

use std::io;
use std::path::PathBuf;
use std::sync::mpsc::{Receiver, RecvTimeoutError, TryRecvError, channel};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError, RwLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use rustyseek_core::store::{self, LoadError};
use rustyseek_core::{Catalog, Source, Track, VolumeIndex};
use rustyseek_win::{Details, DriveWatch, Event, Kind, Place, ReleaseWatch, Volume, explain, wait};

use super::watch::{self, Watch};
use super::{CatchUp, Context, End, Notice, Shared, journal};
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
const TRY_AGAIN: Duration = Duration::from_millis(if cfg!(test) { 100 } else { 10_000 });
/// How often to try the change journal without success before watching the folders instead.
const TRY_JOURNAL: u32 = 2;
/// A drive rests this many times as long as its last scan took before it is scanned again.
const REST: u32 = 10;
/// How long to wait for what a drive has to say. If it takes longer, the others go first.
const A_MOMENT: Duration = Duration::from_millis(50);
/// How long to wait for all drives at the end. Saving takes a few seconds, but a drive that has
/// stopped answering could take for ever.
const LAST_WAIT: Duration = Duration::from_secs(if cfg!(test) { 3 } else { 20 });

/// Which drives to follow.
pub trait Drives: Send + Sync {
    /// Called every few seconds, so it should not touch the drives.
    fn list(&self) -> io::Result<Vec<Place>>;

    fn examine(&self, place: Place) -> Volume {
        place.examine()
    }

    /// Whether the drive keeps a change journal that can be used here. That can change at any time.
    fn has_journal(&self, volume: &Volume) -> bool {
        volume.details.as_ref().is_ok_and(|details| details.file_system == "NTFS")
            && rustyseek_win::open_volume(&volume.id).and_then(|volume| rustyseek_win::journal_info(&volume)).is_ok()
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
    /// The one it has now. That in `volume` can be out of date.
    label: Mutex<String>,
    /// Set when it was given another one.
    relabeled: Arc<Event>,
    /// Not to be scanned before this.
    rests_until: Mutex<Instant>,
    catch_up: CatchUp,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Drive {
    fn new(volume: Volume) -> io::Result<Self> {
        Ok(Self {
            index: OnceLock::new(),
            phase: Mutex::new(Phase::Starting),
            stop: Arc::new(Event::new()?),
            label: Mutex::new(volume.details.as_ref().map_or(String::new(), |details| details.label.clone())),
            relabeled: Arc::new(Event::new()?),
            volume,
            rests_until: Mutex::new(Instant::now()),
            catch_up: CatchUp::new()?,
        })
    }

    /// See [`Volume::mount`].
    pub fn mount(&self) -> &str {
        self.volume.mount()
    }

    pub fn index(&self) -> Option<&Shared> {
        self.index.get()
    }

    pub fn catch_up(&self) -> &CatchUp {
        &self.catch_up
    }

    pub fn phase(&self) -> Phase {
        lock(&self.phase).clone()
    }

    fn set_phase(&self, phase: Phase) {
        *lock(&self.phase) = phase;
    }

    fn publish(&self, mut index: VolumeIndex) -> &Shared {
        index.meta.label = lock(&self.label).clone();
        let mut index = Some(index);
        let shared = self.index.get_or_init(|| Shared::new(index.take().expect("used only once")));
        index.into_iter().for_each(|index| shared.replace(index));
        shared
    }

    /// Runs on a thread of its own until the drive goes or the program ends.
    fn run(&self, settings: &Settings, notify: &dyn Fn(Notice)) -> Ended {
        let file = settings.folder.as_ref().map(|folder| crate::file_for(folder, &self.volume.id));
        let set_phase = |phase| self.set_phase(phase);
        let renew_label = || self.renew_label(&*settings.drives);
        let context = |release| Context {
            stop: &self.stop,
            release,
            relabeled: Some((&self.relabeled, &renew_label)),
            catch_up: &self.catch_up,
            file: file.clone(),
            is_detailed: settings.is_detailed,
            set_phase: &set_phase,
            notify,
        };
        self.load(&context(None));

        let mut last_trouble = None;
        // How often in a row it could not be brought up to date with the journal.
        let mut failures = 0;
        let ended = loop {
            let uses_journal = failures < TRY_JOURNAL && !settings.folders_only && settings.drives.has_journal(&self.volume);
            // Windows can only eject a drive on which nothing is open.
            let watch = |root| Ok((ReleaseWatch::new(&root, self.relabeled.clone())?, root));
            let release = rustyseek_win::open_folder(self.mount()).and_then(watch).ok();
            let end = self.follow(uses_journal, &context(release.as_ref().map(|(watch, _)| watch.wanted().clone())));
            let was_current = matches!(self.phase(), Phase::Current);
            if let Some((watch, root)) = release {
                drop(root);
                watch.done();
            }
            let why = match end {
                End::Stopped => break Ended::Stopped,
                End::Released => break Ended::Released,
                End::Behind(why) | End::Failed(why) => why,
            };
            if !self.is_there(&*settings.drives) {
                break Ended::Missing;
            }
            self.set_phase(Phase::Trouble(why.clone()));
            if last_trouble.as_ref() != Some(&why) {
                notify(Notice::Trouble(why.clone()));
                last_trouble = Some(why);
            }
            failures = if uses_journal && !was_current { failures + 1 } else { 0 };
            let pause = if failures == TRY_JOURNAL { Duration::ZERO } else { TRY_AGAIN };
            if context(None).interruption(pause).is_some() {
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

    /// Asks the drive whether it can still be used, with the medium that was in it at the beginning.
    fn is_there(&self, drives: &dyn Drives) -> bool {
        self.details(drives).is_some()
    }

    /// What the drive is like now. `None` if the medium that was in it at the beginning cannot be used.
    fn details(&self, drives: &dyn Drives) -> Option<Details> {
        let Volume { id, mounts, kind, details, .. } = &self.volume;
        let now = drives.examine(Place { id: id.clone(), mounts: mounts.clone(), kind: *kind }).details.ok()?;
        let then = details.as_ref().ok()?;
        ((now.serial, &now.file_system) == (then.serial, &then.file_system)).then_some(now)
    }

    /// Asks the drive for its label and brings the index up to date with it.
    fn renew_label(&self, drives: &dyn Drives) {
        let Some(Details { label, .. }) = self.details(drives) else { return };
        lock(&self.label).clone_from(&label);
        if let Some(index) = self.index() {
            index.write(|index| index.meta.label = label);
        }
    }

    /// What was saved last time can be searched until something better is there.
    fn load(&self, context: &Context) {
        let (Some(file), Ok(details)) = (&context.file, &self.volume.details) else { return };
        let started = Instant::now();
        match store::load(file) {
            // Another card in the same slot. What is on this one, a scan will tell.
            Ok(index) if !index.meta.is_of(details.serial, &details.file_system) => {}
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
                false => match Watch::start(verbatim(self.mount()), self.volume.kind) {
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
        let progress = Arc::new(Progress::until(context.until()));
        self.set_phase(Phase::Scanning(progress.clone()));
        let started = Instant::now();
        let scanned = if uses_journal { scan_ntfs(&self.volume, true, &progress) } else { scan_folders(&self.volume, &progress) };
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
    /// Set when a drive appears or disappears, or is no longer followed.
    changed: Arc<Event>,
    /// Set when a drive that was being examined has answered.
    answered: Event,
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
            answered: Event::new()?,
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

    /// Saves all indexes and ends all threads, except those whose drives have stopped answering.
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
    /// Receives the reason when it is no longer followed.
    ended: Receiver<Ended>,
    /// The drive is gone, and only the thread is still there.
    is_gone: bool,
}

#[derive(Default)]
struct Found {
    /// All drives to follow, and when each was examined.
    known: Vec<(Volume, Instant)>,
    /// Drives that have not answered yet.
    examining: Vec<(Place, Receiver<Volume>)>,
    running: Vec<Running>,
    /// Drives that Windows has just wanted back, and when to look at them again.
    avoided: Vec<(Volume, Instant)>,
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
                let drives = found.running.iter().filter(|running| !running.is_gone).map(|running| running.drive.clone()).collect();
                *self.drives.write().unwrap_or_else(PoisonError::into_inner) = drives;
            }
            let limit = settling.next().copied().unwrap_or(LOOK_AGAIN);
            let returns = found.avoided.iter().map(|(_, until)| until.saturating_duration_since(Instant::now())).min();
            let limit = returns.map_or(limit, |returns| returns.min(limit));
            let events = [&self.stop, &*self.changed, &self.answered];
            match wait(if found.examining.is_empty() { &events[..2] } else { &events }, Some(limit)) {
                Ok(Some(0)) | Err(_) => break,
                Ok(Some(1)) => {
                    self.changed.reset();
                    settling = SETTLE.iter();
                }
                Ok(_) => {}
            }
        }
        drop(watch);
        found.running.iter().for_each(|running| running.drive.stop.set());
        let until = Instant::now() + LAST_WAIT;
        for running in &found.running {
            let _ = running.ended.recv_timeout(until.saturating_duration_since(Instant::now()));
        }
    }

    /// Nobody waits here for a drive that is gone. Its thread can be stuck in Windows, which may go on
    /// for minutes if the drive is broken.
    fn end_missing(&self, found: &mut Found, places: &[Place]) {
        for mut running in std::mem::take(&mut found.running) {
            let volume = &running.drive.volume;
            let is_there = places.iter().any(|place| place.id == volume.id && place.mounts.first() == volume.mounts.first());
            if !is_there {
                running.is_gone = true;
                running.drive.stop.set();
            }
            let ended = match running.ended.try_recv() {
                Ok(ended) => ended,
                Err(TryRecvError::Disconnected) => Ended::Missing,
                Err(TryRecvError::Empty) => {
                    found.running.push(running);
                    continue;
                }
            };
            if running.is_gone || ended == Ended::Missing {
                (self.notify)(running.drive.mount(), Notice::Gone);
            } else if ended == Ended::Released {
                found.avoided.push((running.drive.volume.clone(), Instant::now() + KEEP_AWAY));
            }
        }
        found.avoided.retain(|(volume, until)| {
            let is_there = places.iter().any(|place| place.id == volume.id);
            // There is no reason to wait should it come back.
            if !is_there {
                (self.notify)(volume.mount(), Notice::Gone);
            }
            is_there && Instant::now() < *until
        });
    }

    /// Examining a drive can wake it up, so this happens only if it may bring something new.
    /// Several drives are asked at the same time, because one can take seconds to wake up.
    fn examine(self: &Arc<Self>, found: &mut Found, places: Vec<Place>) {
        let old = std::mem::take(&mut found.known);
        let mut examining = std::mem::take(&mut found.examining);
        for place in places.into_iter().filter(|place| !place.mounts.is_empty()) {
            let running = found.running.iter().map(|running| &running.drive.volume);
            let is_left_alone = running.chain(found.avoided.iter().map(|(volume, _)| volume)).any(|volume| volume.id == place.id);
            let known = old.iter().find(|(volume, _)| volume.id == place.id && volume.mounts == place.mounts).filter(|(volume, at)| {
                let interval = if matches!(place.kind, Kind::Removable | Kind::Optical) { LOOK_AGAIN } else { TRY_UNUSABLE };
                is_left_alone || volume.details.is_err() && at.elapsed() < interval
            });
            if let Some(known) = known {
                found.known.push(known.clone());
            } else if let Some(at) = examining.iter().position(|(asked, _)| *asked == place) {
                found.examining.push(examining.swap_remove(at));
            } else {
                let answer = self.ask(place.clone());
                found.examining.push((place, answer));
            }
        }
        self.answered.reset();
        let until = Instant::now() + A_MOMENT;
        let Found { known, examining, .. } = found;
        examining.retain(|(_, answer)| match answer.recv_timeout(until.saturating_duration_since(Instant::now())) {
            Ok(volume) => {
                known.push((volume, Instant::now()));
                false
            }
            Err(RecvTimeoutError::Timeout) => true,
            // It has not worked, and the next look is another attempt.
            Err(RecvTimeoutError::Disconnected) => false,
        });
    }

    /// Examines a drive on a thread of its own.
    fn ask(self: &Arc<Self>, place: Place) -> Receiver<Volume> {
        let (report, answer) = channel();
        let inner = self.clone();
        // Without a thread there is no answer, just as if it had not worked.
        let _ = std::thread::Builder::new().name("examining".into()).spawn(move || {
            let _ = report.send(inner.settings.drives.examine(place));
            inner.answered.set();
        });
        answer
    }

    fn start_new(self: &Arc<Self>, found: &mut Found) {
        for (volume, _) in &found.known {
            let is_running = found.running.iter().any(|running| running.drive.volume.id == volume.id);
            let is_avoided = found.avoided.iter().any(|(avoided, _)| avoided.id == volume.id);
            if volume.details.is_err() || is_avoided || is_running {
                continue;
            }
            let Ok(drive) = Drive::new(volume.clone()).map(Arc::new) else { continue };
            let (inner, followed) = (self.clone(), drive.clone());
            let (report, ended) = channel();
            let work = move || {
                let _ = report.send(followed.run(&inner.settings, &|notice| (inner.notify)(followed.mount(), notice)));
                inner.changed.set();
            };
            match std::thread::Builder::new().name(format!("drive {}", drive.mount())).spawn(work) {
                Ok(_) => found.running.push(Running { drive, ended, is_gone: false }),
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
    use std::sync::atomic::{AtomicU32, Ordering::Relaxed};

    use rustyseek_core::{Options, Query, name, time::FixedZone};
    use rustyseek_win::Device;

    use super::*;

    /// Folders that play the part of drives.
    #[derive(Clone, Default)]
    struct Folders {
        places: Arc<Mutex<Vec<Place>>>,
        /// The drives that were examined, in this order.
        examined: Arc<Mutex<Vec<String>>>,
        /// Drives that claim to have a change journal, although their file table cannot be read.
        with_journal: Arc<Mutex<Vec<String>>>,
        /// The serial number of whatever is in the drives, which is also part of the label unless there
        /// is another one.
        serial: Arc<AtomicU32>,
        label: Arc<Mutex<Option<String>>>,
        /// While this is locked, the drives "hanging" and "silent" do not answer.
        hangs: Arc<Mutex<()>>,
    }

    impl Drives for Folders {
        fn list(&self) -> io::Result<Vec<Place>> {
            Ok(lock(&self.places).clone())
        }

        fn examine(&self, place: Place) -> Volume {
            lock(&self.examined).push(place.id.clone());
            if place.id == "silent" {
                drop(lock(&self.hangs));
            }
            let serial = self.serial.load(Relaxed);
            let label = lock(&self.label).clone().unwrap_or_else(|| format!("Card {serial}"));
            let details = Details { label, file_system: "exFAT".into(), serial, ..Details::default() };
            let is_there = Path::new(&place.mounts[0]).is_dir();
            Volume {
                id: place.id,
                mounts: place.mounts,
                kind: place.kind,
                device: Device::default(),
                details: if is_there { Ok(details) } else { Err("the drive is not ready".into()) },
            }
        }

        fn has_journal(&self, volume: &Volume) -> bool {
            if volume.id == "hanging" {
                drop(lock(&self.hangs));
            }
            lock(&self.with_journal).contains(&volume.id)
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

    /// Windows gives every card in the same slot the same id.
    #[test]
    fn another_card_in_the_same_slot_is_not_mistaken_for_the_first() {
        let test = Test::new("cards");
        let [slot, one, two] = ["G", "one", "two"].map(|name| test.folder.join(name));
        for (card, file) in [(&one, "first.raw"), (&two, "second.raw")] {
            fs::create_dir(card).unwrap();
            fs::write(card.join(file), b"1").unwrap();
        }
        let put_in = |card: &PathBuf| {
            let made = std::process::Command::new("cmd").args(["/c", "mklink", "/J"]).args([&slot, card]).output().unwrap();
            assert!(made.status.success());
        };
        put_in(&one);
        test.drives.serial.store(1, Relaxed);
        test.plug_in("slot", "G");
        test.wait_for_notice("G: Current");
        assert_eq!(test.find("raw disk:\"card 1\""), [r"G\first.raw"]);

        // Before anybody looks, the second card is there.
        fs::remove_dir(&slot).unwrap();
        put_in(&two);
        test.drives.serial.store(2, Relaxed);
        fs::remove_dir_all(&one).unwrap();
        test.wait_for_notice("G: Gone");
        assert_eq!(test.wait_for_notice("G: Current"), ["G: Scanning", "G: Scanned", "G: Current"]);
        assert_eq!(test.find("raw disk:\"card 2\""), [r"G\second.raw"]);
        fs::remove_dir(&slot).unwrap();
    }

    /// Where there is a change journal, no scan at the next start would notice it.
    #[test]
    fn a_drive_that_was_given_another_label_is_found_by_it() {
        let test = Test::new("label");
        fs::create_dir(test.folder.join("D")).unwrap();
        fs::write(test.folder.join(r"D\report.pdf"), b"1").unwrap();
        let place = Place { id: "disk".into(), mounts: vec![test.mount("D")], kind: Kind::Fixed };
        let volume = test.drives.examine(place);
        let mut index = scan_folders(&volume, &Progress::default()).unwrap();
        index.meta.label = "Backup".into();
        let file = crate::file_for(&test.folder.join("saved"), "disk");
        store::save(&index, &file).unwrap();

        let (drive, stop) = (Drive::new(volume).unwrap(), Arc::new(Event::new().unwrap()));
        drive.load(&Context {
            stop: &stop,
            release: None,
            relabeled: None,
            catch_up: &drive.catch_up,
            file: Some(file),
            is_detailed: false,
            set_phase: &|_| {},
            notify: &|_| {},
        });
        let find = |text: &str| {
            let query = Query::parse(text, 0, &FixedZone(0));
            drive.index().unwrap().read(|index| Catalog { volumes: vec![index] }.search(&query, &Options::default()).hits.len())
        };
        assert_eq!(["disk:backup report", "disk:\"card 0\" report"].map(find), [0, 1]);
    }

    #[test]
    fn a_label_given_while_a_drive_is_followed_counts_at_once() {
        let test = Test::new("relabeled");
        fs::create_dir(test.folder.join("D")).unwrap();
        fs::write(test.folder.join(r"D\report.pdf"), b"1").unwrap();
        test.plug_in("disk", "D");
        test.wait_for_notice("D: Current");
        let is_found_by = |label: &str| !test.find(&format!("report disk:\"{label}\"")).is_empty();
        assert!(is_found_by("card 0"));
        *lock(&test.drives.label) = Some("Backup".into());
        let drive = test.monitor.drives().remove(0);
        drive.relabeled.set();
        test.wait_for("the new label", || is_found_by("backup"));
        assert!(!is_found_by("card 0"));

        // The next scan does not bring back the old one.
        test.unplug("disk");
        test.wait_for_notice("D: Gone");
        let stop = Arc::new(Event::new().unwrap());
        let context = Context {
            stop: &stop,
            release: None,
            relabeled: None,
            catch_up: &drive.catch_up,
            file: None,
            is_detailed: false,
            set_phase: &|_| {},
            notify: &|_| {},
        };
        *lock(&drive.rests_until) = Instant::now();
        assert!(drive.scan(false, "a test".into(), &context).is_ok());
        assert_eq!(drive.index().unwrap().read(|index| index.meta.label.clone()), "Backup");
        // Another medium has its own label.
        test.drives.serial.store(1, Relaxed);
        *lock(&test.drives.label) = Some("Other".into());
        drive.renew_label(&test.drives);
        assert_eq!(drive.index().unwrap().read(|index| index.meta.label.clone()), "Backup");
    }

    /// First everything on it has to be closed, and then it goes.
    #[test]
    fn a_drive_that_was_ejected_is_reported_as_gone() {
        let test = Test::new("ejected");
        let place = Place { id: "stick".into(), mounts: vec![test.mount("E")], kind: Kind::Removable };
        let volume = test.drives.examine(place.clone());
        let mut found = Found { avoided: vec![(volume, Instant::now() + KEEP_AWAY)], ..Found::default() };
        test.monitor.inner.end_missing(&mut found, &[place]);
        assert!(found.avoided.len() == 1 && lock(&test.notices).is_empty());
        test.monitor.inner.end_missing(&mut found, &[]);
        assert!(found.avoided.is_empty());
        assert_eq!(*lock(&test.notices), ["E: Gone"]);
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
        let (started, stop) = (Instant::now(), Arc::new(Event::new().unwrap()));
        let context = Context {
            stop: &stop,
            release: None,
            relabeled: None,
            catch_up: &drive.catch_up,
            file: None,
            is_detailed: false,
            set_phase: &|_| {},
            notify: &|_| {},
        };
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

    /// Windows can refuse to read a drive directly, although it is NTFS and has a change journal.
    #[test]
    fn a_drive_whose_file_table_cannot_be_read_is_followed_by_its_folders() {
        let test = Test::new("table");
        fs::create_dir(test.folder.join("E")).unwrap();
        fs::write(test.folder.join(r"E\old"), b"1").unwrap();
        lock(&test.drives.with_journal).push("disk".into());
        test.plug_in("disk", "E");
        let notices = test.wait_for_notice("E: Current");
        // Another attempt could have worked.
        assert_eq!(notices, ["E: Scanning", "E: Trouble", "E: Scanning", "E: Scanning", "E: Scanned", "E: Current"]);
        fs::write(test.folder.join(r"E\new"), b"1").unwrap();
        test.wait_for("the new file", || test.find("new") == [r"E\new"] && test.find("old") == [r"E\old"]);
    }

    #[test]
    fn a_drive_that_does_not_answer_keeps_nobody_waiting() {
        let mut test = Test::new("hanging");
        ["E", "F", "G", "H"].iter().for_each(|name| fs::create_dir(test.folder.join(name)).unwrap());
        let hangs = test.drives.hangs.clone();
        let hanging = lock(&hangs);
        test.plug_in("silent", "H");
        test.plug_in("hanging", "G");
        test.wait_for("the drive", || test.monitor.drives().len() == 1);
        test.plug_in("disk", "E");
        test.wait_for_notice("E: Current");
        test.unplug("hanging");
        test.plug_in("another", "F");
        test.wait_for_notice("F: Current");
        // It cannot be searched any more, but it is gone only once it has let go of everything.
        assert_eq!(test.monitor.drives().len(), 2);
        assert!(!lock(&test.notices).iter().any(|notice| notice == "G: Gone"));
        drop(hanging);
        // They do not wait for each other, so either can be the first.
        let is_reported = |notice: &str| lock(&test.notices).iter().any(|other| other == notice);
        test.wait_for("the end of one and the start of the other", || is_reported("G: Gone") && is_reported("H: Current"));

        // The program can end all the same.
        let _hanging = lock(&hangs);
        test.plug_in("hanging", "G");
        test.wait_for("the drive", || test.monitor.drives().len() == 4);
        let started = Instant::now();
        test.monitor.stop();
        assert!(started.elapsed() < LAST_WAIT * 2);
        assert_eq!(fs::read_dir(test.folder.join("saved")).unwrap().count(), 3);
    }
}
