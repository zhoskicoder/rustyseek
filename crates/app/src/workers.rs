//! Everything that can take long: icons, opening things, and looking whether files still exist.

use std::collections::{HashMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::io;
use std::os::windows::ffi::OsStringExt;
use std::path::PathBuf;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::time::Duration;

use rustyseek_core::name;
use rustyseek_gui::{App, Com, IconOf, Picture, Verb};

use crate::store::{History, Options, Target};

/// The Windows settings are an app too.
const SETTINGS_APP: &str = r"shell:AppsFolder\windows.immersivecontrolpanel_cw5n1h2txyewy!microsoft.windows.immersivecontrolpanel";
/// These files have icons of their own. All others look like others with the same extension.
const WITH_OWN_ICON: [&str; 9] = ["exe", "lnk", "ico", "url", "scr", "cpl", "msc", "appref-ms", "library-ms"];

/// What the workers do with the world outside of this program.
pub trait Shell: Send + Sync + 'static {
    fn apps(&self) -> io::Result<Vec<App>>;
    fn open(&self, what: &OsStr, verb: Verb) -> io::Result<()>;
    fn reveal(&self, path: &OsStr) -> io::Result<()>;
    fn exists(&self, path: &OsStr) -> bool;
}

/// The shell of this PC.
pub struct Windows;

impl Shell for Windows {
    fn apps(&self) -> io::Result<Vec<App>> {
        rustyseek_gui::apps()
    }
    fn open(&self, what: &OsStr, verb: Verb) -> io::Result<()> {
        rustyseek_gui::open(what, verb)
    }
    fn reveal(&self, path: &OsStr) -> io::Result<()> {
        rustyseek_gui::reveal(path)
    }
    fn exists(&self, path: &OsStr) -> bool {
        std::fs::symlink_metadata(path).is_ok()
    }
}

/// How Windows wants to be told about a path.
pub fn os_path(path: &[u8]) -> OsString {
    OsString::from_wide(&name::to_utf16(path))
}

/// What Windows can open.
pub fn address(target: &Target) -> OsString {
    match target {
        Target::File(path) => os_path(path),
        Target::App(id) => format!(r"shell:AppsFolder\{id}").into(),
        Target::Setting(address) => address.into(),
    }
}

/// Whose icon to show for something.
pub fn icon_of(target: &Target, is_folder: bool) -> IconOf {
    match target {
        Target::App(_) => IconOf::Item(address(target)),
        Target::Setting(_) => IconOf::Item(SETTINGS_APP.into()),
        // A drive.
        Target::File(path) if path.len() <= 3 => IconOf::Item(os_path(path)),
        Target::File(_) if is_folder => IconOf::Item(std::env::var_os("SystemRoot").unwrap_or_else(|| r"C:\Windows".into())),
        Target::File(path) => {
            let own = path.rsplit(|byte| *byte == b'\\').next().unwrap_or_default();
            let dot = own.iter().rposition(|byte| *byte == b'.');
            let extension = dot.map_or(String::new(), |at| name::display(&own[at + 1..]).to_lowercase());
            if WITH_OWN_ICON.contains(&extension.as_str()) {
                IconOf::Item(os_path(path))
            } else {
                IconOf::Type(if extension.is_empty() { "file".into() } else { format!("file.{extension}").into() })
            }
        }
    }
}

struct Wanted {
    icons: Vec<(IconOf, u32)>,
    is_over: bool,
}

/// What to draw as an icon.
#[derive(Debug, PartialEq)]
pub enum Icon<'a> {
    /// It comes in a moment.
    Loading,
    Missing,
    /// The same number always means the same picture.
    Picture(u64, &'a Picture),
}

/// An icon that has been loaded.
struct Known {
    number: u64,
    picture: Option<Picture>,
    used: u64,
}

/// What an icon is of, and how many pixels it is wide.
type Which = (IconOf, u32);

/// Icons that have been loaded, and the threads that load them.
pub struct Icons {
    known: HashMap<Which, Known>,
    /// How much memory the pictures need.
    bytes: usize,
    asked: HashSet<Which>,
    /// Grows with each use, to find out which icons have not been used for a long time.
    clock: u64,
    wanted: Arc<(Mutex<Wanted>, Condvar)>,
}

impl Icons {
    const MOST_BYTES: usize = 6 << 20;
    /// Somebody who scrolls fast does not wait for more than one screen of icons.
    const MOST_WANTED: usize = 60;

    /// `loaded` is called in another thread.
    pub fn start(loaded: impl Fn(IconOf, u32, Option<Picture>) + Clone + Send + 'static) -> io::Result<Self> {
        let wanted = Arc::new((Mutex::new(Wanted { icons: Vec::new(), is_over: false }), Condvar::new()));
        for _ in 0..2 {
            let (wanted, loaded) = (wanted.clone(), loaded.clone());
            std::thread::Builder::new().name("icons".into()).spawn(move || {
                let Ok(_com) = Com::start() else { return };
                loop {
                    let (of, pixels) = {
                        let mut waiting = wanted.0.lock().unwrap_or_else(PoisonError::into_inner);
                        loop {
                            if waiting.is_over {
                                return;
                            }
                            // The last one is the one that is on the screen now.
                            match waiting.icons.pop() {
                                Some(next) => break next,
                                None => waiting = wanted.1.wait(waiting).unwrap_or_else(PoisonError::into_inner),
                            }
                        }
                    };
                    let picture = rustyseek_gui::icon(&of, pixels);
                    loaded(of, pixels, picture);
                }
            })?;
        }
        Ok(Self { known: HashMap::new(), bytes: 0, asked: HashSet::new(), clock: 0, wanted })
    }

    pub fn get(&mut self, of: IconOf, pixels: u32) -> Icon<'_> {
        self.clock += 1;
        let which = (of, pixels);
        if !self.known.contains_key(&which) {
            if self.asked.insert(which.clone()) {
                let mut waiting = self.wanted.0.lock().unwrap_or_else(PoisonError::into_inner);
                if waiting.icons.len() >= Self::MOST_WANTED {
                    // It can be asked for again.
                    self.asked.remove(&waiting.icons.remove(0));
                }
                waiting.icons.push(which);
                self.wanted.1.notify_one();
            }
            return Icon::Loading;
        }
        let known = self.known.get_mut(&which).expect("it was just found");
        known.used = self.clock;
        known.picture.as_ref().map_or(Icon::Missing, |picture| Icon::Picture(known.number, picture))
    }

    pub fn add(&mut self, of: IconOf, pixels: u32, picture: Option<Picture>) {
        let which = (of, pixels);
        self.asked.remove(&which);
        self.clock += 1;
        self.bytes += Self::size(picture.as_ref());
        let known = Known { number: self.clock, picture, used: self.clock };
        if let Some(before) = self.known.insert(which, known) {
            self.bytes -= Self::size(before.picture.as_ref());
        }
        if self.bytes > Self::MOST_BYTES {
            let mut used: Vec<u64> = self.known.values().map(|known| known.used).collect();
            let middle = used.len() / 2;
            let middle = *used.select_nth_unstable(middle).1;
            self.keep(|known| known.used >= middle);
        }
    }

    /// Gives everything another chance that had no icon, perhaps only because Windows was busy.
    pub fn forget_missing(&mut self) {
        self.keep(|known| known.picture.is_some());
    }

    fn keep(&mut self, is_wanted: impl Fn(&Known) -> bool) {
        self.known.retain(|_, known| is_wanted(known));
        self.bytes = self.known.values().map(|known| Self::size(known.picture.as_ref())).sum();
    }

    fn size(picture: Option<&Picture>) -> usize {
        // Something for the names, too.
        200 + picture.map_or(0, |picture| picture.pixels.len())
    }

    /// Whether nothing is being loaded.
    #[cfg(test)]
    pub fn is_idle(&self) -> bool {
        self.asked.is_empty()
    }
}

impl Drop for Icons {
    fn drop(&mut self) {
        self.wanted.0.lock().unwrap_or_else(PoisonError::into_inner).is_over = true;
        self.wanted.1.notify_all();
    }
}

#[derive(Debug)]
pub enum Task {
    Open {
        target: Target,
        name: String,
        verb: Verb,
    },
    Reveal {
        path: Vec<u8>,
        name: String,
    },
    ReadApps,
    /// Look which of these files are missing.
    Check(Vec<Vec<u8>>),
    SaveHistory(PathBuf, History),
    SaveOptions(PathBuf, Options),
}

pub enum Done {
    /// This could not be opened, for this reason.
    NotOpened(String, String),
    /// Something else did not work, for this reason.
    Failed(String, String),
    Apps(Vec<App>),
    Missing(HashSet<Vec<u8>>),
}

/// A thread that does one thing after the other.
pub struct Worker {
    tasks: Option<Sender<Task>>,
    /// Nothing is ever sent. It is closed when the thread ends.
    end: Receiver<()>,
    patience: Duration,
}

impl Worker {
    /// `patience` is how long the program waits at its end for what is not done yet.
    pub fn start(name: &str, patience: Duration, shell: Arc<dyn Shell>, done: impl Fn(Done) + Send + 'static) -> io::Result<Self> {
        let (sender, tasks) = channel();
        let (is_running, end) = channel::<()>();
        std::thread::Builder::new().name(name.into()).spawn(move || {
            let _is_running = is_running;
            let Ok(_com) = Com::start() else { return };
            for task in tasks {
                work(task, &*shell, &done);
            }
        })?;
        Ok(Self { tasks: Some(sender), end, patience })
    }

    pub fn give(&self, task: Task) {
        if let Some(tasks) = &self.tasks {
            let _ = tasks.send(task);
        }
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.tasks = None;
        let _ = self.end.recv_timeout(self.patience);
    }
}

/// Does one thing in a thread of its own. Opening a file on a server that is switched off can take a minute,
/// and must not keep the next one waiting.
pub fn do_apart(task: Task, shell: Arc<dyn Shell>, done: impl Fn(Done) + Send + 'static) -> io::Result<()> {
    let run = move || {
        if let Ok(_com) = Com::start() {
            work(task, &*shell, &done);
        }
    };
    std::thread::Builder::new().name("open".into()).spawn(run).map(drop)
}

fn work(task: Task, shell: &dyn Shell, done: &impl Fn(Done)) {
    match task {
        Task::Open { target, name, verb } => {
            if let Err(error) = shell.open(&address(&target), verb)
                && !was_declined(&error)
            {
                done(Done::NotOpened(name, explain(&error)));
            }
        }
        Task::Reveal { path, name } => {
            if let Err(error) = shell.reveal(&os_path(&path)) {
                done(Done::NotOpened(name, explain(&error)));
            }
        }
        Task::ReadApps => {
            if let Ok(apps) = shell.apps() {
                done(Done::Apps(apps));
            }
        }
        Task::Check(paths) => {
            let is_missing = |path: &Vec<u8>| !shell.exists(&os_path(path));
            done(Done::Missing(paths.into_iter().filter(is_missing).collect()));
        }
        Task::SaveHistory(folder, history) => save(history.save(&folder), done),
        Task::SaveOptions(folder, options) => save(options.save(&folder), done),
    }
}

fn save(result: io::Result<()>, done: &impl Fn(Done)) {
    if let Err(error) = result {
        done(Done::Failed("Your settings were not saved".into(), explain(&error)));
    }
}

/// The user has said no when Windows asked.
fn was_declined(error: &io::Error) -> bool {
    /// `ERROR_CANCELLED`, plain and as an `HRESULT`.
    const CANCELLED: [i32; 2] = [1223, 0x8007_04C7_u32 as i32];
    error.raw_os_error().is_some_and(|code| CANCELLED.contains(&code))
}

/// Without the number, which nobody can use.
fn explain(error: &io::Error) -> String {
    let text = error.to_string();
    text.split(" (").next().unwrap_or(&text).trim_end_matches('.').to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn files_of_one_kind_share_an_icon() {
        let of = |path: &str, is_folder| icon_of(&Target::File(path.into()), is_folder);
        assert_eq!(of(r"C:\a\Report.PDF", false), of(r"D:\b.c\x.pdf", false));
        assert_eq!(of(r"C:\a\x.pdf", false), IconOf::Type("file.pdf".into()));
        assert_eq!(of(r"C:\a.b\Makefile", false), IconOf::Type("file".into()));
        assert_eq!(of(r"C:\a\Setup.EXE", false), IconOf::Item(r"C:\a\Setup.EXE".into()));
        assert_eq!(of(r"C:\a", true), of(r"D:\other", true));
        assert_eq!(of(r"D:\", true), IconOf::Item(r"D:\".into()));
    }

    #[test]
    fn work_is_done_in_other_threads() {
        let (sender, results) = channel();
        let other = sender.clone();
        let worker = Worker::start("test", Duration::ZERO, Arc::new(Windows), move |done| sender.send(done).unwrap()).unwrap();
        let here = std::env::temp_dir().to_str().unwrap().as_bytes().to_vec();
        worker.give(Task::Check(vec![here, br"C:\no such file".to_vec()]));
        let Ok(Done::Missing(missing)) = results.recv_timeout(Duration::from_secs(20)) else { panic!() };
        assert_eq!(missing, HashSet::from([br"C:\no such file".to_vec()]));
        let task = Task::Open { target: Target::File(br"C:\no such file".to_vec()), name: "x".into(), verb: Verb::Open };
        do_apart(task, Arc::new(Windows), move |done| other.send(done).unwrap()).unwrap();
        let Ok(Done::NotOpened(name, why)) = results.recv_timeout(Duration::from_secs(20)) else { panic!() };
        assert!(name == "x" && !why.is_empty() && !why.contains('('), "{why}");
    }

    #[test]
    fn icons_are_loaded_once() {
        let (sender, results) = channel();
        let mut icons = Icons::start(move |of, pixels, picture| sender.send((of, pixels, picture)).unwrap()).unwrap();
        let of = IconOf::Type("file.txt".into());
        assert!([icons.get(of.clone(), 32) == Icon::Loading, icons.get(of.clone(), 32) == Icon::Loading] == [true; 2]);
        let (loaded, pixels, picture) = results.recv_timeout(Duration::from_secs(20)).unwrap();
        assert!(loaded == of && picture.as_ref().is_some_and(|picture| picture.width == 32));
        icons.add(loaded, pixels, picture);
        assert!(matches!(icons.get(of.clone(), 32), Icon::Picture(..)));
        assert!(results.recv_timeout(Duration::from_millis(50)).is_err(), "only once");
        // Another monitor needs another size.
        assert_eq!(icons.get(of.clone(), 48), Icon::Loading);
        // What had no icon can have one later.
        let other = IconOf::Item(r"C:\no such file.exe".into());
        icons.add(other.clone(), 32, None);
        assert_eq!(icons.get(other.clone(), 32), Icon::Missing);
        icons.forget_missing();
        assert_eq!(icons.get(other, 32), Icon::Loading);
        assert!(matches!(icons.get(of, 32), Icon::Picture(..)));
        assert!(was_declined(&io::Error::from_raw_os_error(1223)));
    }
}
