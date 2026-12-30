//! The steps of installing and removing. Each can be done again, so that a second attempt repairs what an
//! interrupted one has left.

use std::fs;
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use rustyseek_win::{Hive, Key, Known, check_private_dir, explain, known_folder, remove_key};

use crate::system::System;
use crate::{APP, LICENSES, SERVICE_PROGRAM, SETUP};

/// The name of the program in the registry.
const NAME: &str = "RustySeek";
const WEBSITE: &str = "https://github.com/zhoskicoder/rustyseek";

/// Where everything goes.
pub struct Places {
    pub programs: PathBuf,
    /// The index. The service makes this folder itself.
    pub data: PathBuf,
    pub shortcut: PathBuf,
    pub hive: Hive,
    /// The key with `Run` and `Uninstall`.
    pub key: String,
}

impl Places {
    /// Those of this PC.
    pub fn real() -> io::Result<Self> {
        Ok(Self {
            programs: known_folder(Known::ProgramFiles)?.join(NAME),
            data: known_folder(Known::ProgramData)?.join(NAME),
            shortcut: known_folder(Known::StartMenu)?.join("RustySeek.lnk"),
            hive: Hive::Machine,
            key: r"Software\Microsoft\Windows\CurrentVersion".into(),
        })
    }

    pub fn app(&self) -> PathBuf {
        self.programs.join(APP)
    }

    fn run_key(&self) -> String {
        format!(r"{}\Run", self.key)
    }

    fn uninstall_key(&self) -> String {
        format!(r"{}\Uninstall\{NAME}", self.key)
    }
}

/// The version that is installed, or `None`.
pub fn installed_version(places: &Places) -> Option<String> {
    Key::open(places.hive, &places.uninstall_key()).ok()??.text("DisplayVersion").ok()?
}

type Say<'a> = &'a dyn Fn(&str);

/// Installs these programs, or replaces those of another version. If that fails, everything is as before.
///
/// # Errors
/// What went wrong, and what that means for the user.
pub fn install(places: &Places, programs: &[(&str, &[u8])], version: &str, system: &dyn System, say: Say) -> Result<(), String> {
    let is_first = installed_version(places).is_none();
    let mut exchange = Exchange::default();
    let Err(why) = try_to_install(places, programs, version, system, say, &mut exchange) else { return Ok(()) };
    say("Undoing everything");
    if !is_first {
        exchange.undo(system);
        let service = places.programs.join(SERVICE_PROGRAM);
        let works = service.is_file() && system.install_service(&service).and_then(|()| system.start_service()).is_ok();
        let version = if works { "The version from before is still there." } else { "Please start this program again." };
        return Err(format!("{why}\n\n{version}"));
    }
    let left = undo(places, system, &|_| {});
    Err(if left.is_empty() {
        format!("{why}\n\nEverything has been undone.")
    } else {
        format!("{why}\n\nThese things could not be undone:\n{}", left.join("\n"))
    })
}

fn try_to_install(
    places: &Places,
    programs: &[(&str, &[u8])],
    version: &str,
    system: &dyn System,
    say: Say,
    exchange: &mut Exchange,
) -> Result<(), String> {
    let because = |what: &'static str| move |error: io::Error| format!("{what}: {}.", explain(&error));
    let writing = |path: &Path, error: io::Error| format!("{} cannot be written: {}.", path.display(), explain(&error));
    // Whoever is looking for something can go on with that until everything new is there.
    say("Copying the programs");
    // Without administrator rights this fails, and nothing has to be undone.
    fs::create_dir_all(&places.programs).map_err(because("The folder for the programs cannot be made"))?;
    system.prepare_data(&places.data).map_err(because("The folder for the index cannot be used"))?;
    let paths: Vec<PathBuf> = programs.iter().map(|(name, _)| places.programs.join(name)).collect();
    for (path, (_, bytes)) in paths.iter().zip(programs) {
        exchange.prepare(path, bytes).map_err(|error| writing(path, error))?;
    }
    say("Closing RustySeek");
    system.close_windows(&places.app()).map_err(because("The running RustySeek does not close"))?;
    say("Stopping the service");
    system.stop_service().map_err(because("The service from before does not stop"))?;
    for path in &paths {
        exchange.put(path).map_err(|error| writing(path, error))?;
    }
    say("Starting the service");
    system.install_service(&places.programs.join(SERVICE_PROGRAM)).map_err(because("The service cannot be installed"))?;
    system.start_service().map_err(because("The service does not start"))?;
    say("Adding RustySeek to the start menu");
    system.make_shortcut(&places.shortcut, &places.app()).map_err(because("The start menu cannot be changed"))?;
    let size: usize = programs.iter().map(|(_, bytes)| bytes.len()).sum();
    register(places, version, size).map_err(because("The registry cannot be changed"))?;
    // It works by now, even if something from before has to stay for a while.
    exchange.finish(system);
    Ok(())
}

/// Programs that take the places of others, all of them or none.
#[derive(Default)]
struct Exchange {
    /// New files that wait next to the old ones.
    new: Vec<PathBuf>,
    /// Those that are in their places, and where the old ones are now.
    done: Vec<(PathBuf, Option<PathBuf>)>,
}

impl Exchange {
    /// Writes a new file next to the old one. That is what fails most easily, and nothing has changed yet.
    fn prepare(&mut self, path: &Path, bytes: &[u8]) -> io::Result<()> {
        let new = with_end(path, ".new");
        self.new.push(new.clone());
        fs::write(&new, bytes)?;
        fs::File::options().write(true).open(&new)?.sync_all()
    }

    /// Puts it in its place.
    fn put(&mut self, path: &Path) -> io::Result<()> {
        let old = path.symlink_metadata().is_ok().then(|| set_aside(path, ".old")).transpose()?;
        let result = patiently(|| fs::rename(with_end(path, ".new"), path));
        self.done.push((path.into(), old));
        result
    }

    /// Puts the old ones back.
    fn undo(self, system: &dyn System) {
        if !self.done.is_empty() {
            // The new service may run already.
            let _ = system.stop_service();
        }
        for (path, old) in self.done.into_iter().rev() {
            // Not with the same ending, or it would take the place of the old one.
            if path.symlink_metadata().is_ok()
                && let Ok(new) = set_aside(&path, ".new")
            {
                discard(&new, system);
            }
            if let Some(old) = old {
                let _ = patiently(|| fs::rename(&old, &path));
            }
        }
        self.new.iter().for_each(|new| _ = fs::remove_file(new));
    }

    /// Removes the old ones.
    fn finish(&mut self, system: &dyn System) {
        self.done.drain(..).filter_map(|(_, old)| old).for_each(|old| discard(&old, system));
    }
}

/// Deletes a file now, or if it is in use, when Windows starts the next time.
fn discard(file: &Path, system: &dyn System) {
    if fs::remove_file(file).is_err() {
        let _ = system.delete_at_restart(file);
    }
}

fn with_end(path: &Path, end: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(end);
    name.into()
}

/// Gives a file another name with this ending and a number. That is also possible with a program that is running,
/// which cannot be replaced or deleted. Nobody needs files any more that have such a name already.
fn set_aside(path: &Path, end: &str) -> io::Result<PathBuf> {
    let is_free = |name: &PathBuf| fs::remove_file(name).is_ok() || name.symlink_metadata().is_err();
    let name = (0..100).map(|i| with_end(path, &format!("{end}{i}"))).find(is_free).ok_or(ErrorKind::AlreadyExists)?;
    patiently(|| fs::rename(path, &name))?;
    Ok(name)
}

fn register(places: &Places, version: &str, size: usize) -> io::Result<()> {
    let app = places.app();
    let setup = places.programs.join(SETUP);
    Key::create(places.hive, &places.run_key())?.set_text(NAME, &format!("\"{}\" --hidden", app.display()))?;
    let key = Key::create(places.hive, &places.uninstall_key())?;
    for (name, value) in [
        ("DisplayName", NAME.to_owned()),
        ("DisplayIcon", app.display().to_string()),
        ("Publisher", "RustySeek (open source)".into()),
        ("URLInfoAbout", WEBSITE.into()),
        ("InstallLocation", places.programs.display().to_string()),
        ("UninstallString", format!("\"{}\" --uninstall", setup.display())),
        ("QuietUninstallString", format!("\"{}\" --uninstall --quiet", setup.display())),
    ] {
        key.set_text(name, &value)?;
    }
    for (name, value) in [("NoModify", 1), ("NoRepair", 1), ("EstimatedSize", size.div_ceil(1024) as u32)] {
        key.set_number(name, value)?;
    }
    // The last one, because it means that everything is there.
    key.set_text("DisplayVersion", version)
}

/// What is still there after [`remove`].
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Left {
    /// What could not be removed, and why.
    pub things: Vec<String>,
    /// The user keeps two small text files. That is so if the administrator who removes RustySeek is somebody
    /// else, because nobody gets into the folder of another user from here.
    pub has_settings: bool,
}

/// Removes everything that belongs to RustySeek, and nothing else. Goes on after errors.
pub fn remove(places: &Places, system: &dyn System, say: Say) -> Left {
    let app = places.app();
    say("Closing RustySeek");
    let closed = system.close_windows(&app);
    let has_settings = app.is_file() && system.forget_user(&app).is_err();
    let mut things = undo(places, system, say);
    if let Err(error) = closed {
        things.insert(0, format!("The running window: {}", explain(&error)));
    }
    Left { things, has_settings }
}

/// Removes everything that [`install`] has made, and the index.
fn undo(places: &Places, system: &dyn System, say: Say) -> Vec<String> {
    let mut left = Vec::new();
    let mut note = |what: &str, result: io::Result<()>| {
        if let Err(error) = result
            && error.kind() != ErrorKind::NotFound
        {
            left.push(format!("{what}: {}", explain(&error)));
        }
    };
    say("Removing the service");
    note("The service still runs", system.stop_service());
    note("The service", system.remove_service());
    say("Removing the index");
    note(&places.data.display().to_string(), remove_data(&places.data));
    say("Removing the programs");
    note(&places.shortcut.display().to_string(), fs::remove_file(&places.shortcut));
    note("The start with Windows", forget_start(places));
    note(&places.programs.display().to_string(), remove_programs(&places.programs, system));
    // At the very end, so that it can be used once more if something has interrupted this.
    note("The entry in the list of installed apps", remove_key(places.hive, &places.uninstall_key()));
    left
}

fn forget_start(places: &Places) -> io::Result<()> {
    let path = places.run_key();
    match Key::open(places.hive, &path)?.map(|key| key.text(NAME)).transpose()?.flatten() {
        Some(_) => Key::create(places.hive, &path)?.remove(NAME),
        None => Ok(()),
    }
}

/// Only a folder that nobody but administrators could change is removed with everything in it.
fn remove_data(folder: &Path) -> io::Result<()> {
    if folder.symlink_metadata().is_err_and(|error| error.kind() == ErrorKind::NotFound) {
        return Ok(());
    }
    check_private_dir(folder)?;
    patiently(|| fs::remove_dir_all(folder))
}

/// Removes the files that this program has written. Whatever else somebody has put there stays.
///
/// What is in use cannot be deleted, and this program is one of those files. But it can be moved out of the way,
/// and is deleted when Windows starts the next time.
fn remove_programs(folder: &Path, system: &dyn System) -> io::Result<()> {
    const OURS: [&str; 4] = [APP, SERVICE_PROGRAM, SETUP, LICENSES];
    // The names that [`Exchange`] uses.
    let is_ours = |name: &str| {
        let is_number = |text: &str| text.len() <= 2 && text.bytes().all(|byte| byte.is_ascii_digit());
        let is_end = |end: &str| end.is_empty() || [".new", ".old"].iter().any(|own| end.strip_prefix(own).is_some_and(is_number));
        OURS.iter().any(|own| name.strip_prefix(own).is_some_and(is_end))
    };
    let own = std::env::current_exe().unwrap_or_default();
    let (mut in_use, mut has_others) = (Vec::new(), false);
    for file in fs::read_dir(folder)? {
        let file = file?;
        let path = file.path();
        if !file.file_name().to_str().is_some_and(is_ours) {
            has_others = true;
        } else if path.as_os_str().eq_ignore_ascii_case(&own) {
            // This one comes last. Until then everything can be repeated.
            in_use.push(path);
        } else if patiently(|| fs::remove_file(&path)).is_err() {
            in_use.insert(0, path);
        }
    }
    let mut must_wait = false;
    if !in_use.is_empty() {
        let elsewhere = system.waste_folder().ok();
        for path in in_use {
            let name = path.file_name().unwrap_or_default();
            let moved = elsewhere.as_ref().map(|folder| folder.join(name)).filter(|to| fs::rename(&path, to).is_ok());
            // Under its own name, it would be deleted even if RustySeek has been installed again by then.
            let is_program = OURS.iter().any(|own| name == *own);
            must_wait |= moved.is_none();
            let left = moved.map_or_else(|| if is_program { set_aside(&path, ".old") } else { Ok(path) }, Ok)?;
            system.delete_at_restart(&left)?;
        }
        // Windows deletes in this order.
        elsewhere.iter().try_for_each(|folder| system.delete_at_restart(folder))?;
    }
    match (has_others, must_wait) {
        (true, _) => Err(io::Error::other("somebody has put other files there, so the folder stays")),
        (false, true) => system.delete_at_restart(folder),
        (false, false) => patiently(|| fs::remove_dir(folder)),
    }
}

/// Tries again for a while, because files are closed a moment after their program has ended, and virus scanners
/// look at new ones.
fn patiently(action: impl Fn() -> io::Result<()>) -> io::Result<()> {
    const PATIENCE: Duration = Duration::from_millis(if cfg!(test) { 300 } else { 3_000 });
    let started = Instant::now();
    loop {
        match action() {
            Err(error) if error.kind() != ErrorKind::NotFound && started.elapsed() < PATIENCE => {
                std::thread::sleep(Duration::from_millis(100));
            }
            result => return result,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    /// Writes down what it is told, and refuses one thing.
    #[derive(Default)]
    struct Fake {
        log: RefCell<Vec<String>>,
        refuse: &'static str,
        /// Where files go that are in use.
        waste: Option<PathBuf>,
    }

    impl Fake {
        fn note(&self, what: &str) -> io::Result<()> {
            self.log.borrow_mut().push(what.into());
            if what == self.refuse { Err(io::Error::other("refused by the test")) } else { Ok(()) }
        }
    }

    impl System for Fake {
        fn close_windows(&self, _: &Path) -> io::Result<()> {
            self.note("close")
        }
        fn forget_user(&self, _: &Path) -> io::Result<()> {
            self.note("forget")
        }
        fn prepare_data(&self, _: &Path) -> io::Result<()> {
            self.note("data")
        }
        fn waste_folder(&self) -> io::Result<PathBuf> {
            let folder = self.waste.clone().ok_or(ErrorKind::PermissionDenied)?;
            fs::create_dir_all(&folder).map(|()| folder)
        }
        fn install_service(&self, program: &Path) -> io::Result<()> {
            assert!(program.is_file(), "the program has to be there first");
            self.note("install")
        }
        fn start_service(&self) -> io::Result<()> {
            self.note("start")
        }
        fn stop_service(&self) -> io::Result<()> {
            self.note("stop")
        }
        fn remove_service(&self) -> io::Result<()> {
            self.note("remove")
        }
        fn make_shortcut(&self, file: &Path, _: &Path) -> io::Result<()> {
            fs::write(file, "link")?;
            self.note("shortcut")
        }
        fn delete_at_restart(&self, path: &Path) -> io::Result<()> {
            self.note(&format!("later {}", path.file_name().unwrap().display()))
        }
    }

    /// A PC in a folder for temporary files.
    struct Pc(PathBuf, Places);

    impl Pc {
        fn new(name: &str) -> Self {
            let folder = std::env::temp_dir().join(format!("rustyseek setup {name} {}", std::process::id()));
            fs::create_dir_all(&folder).unwrap();
            let places = Places {
                programs: folder.join("programs"),
                data: folder.join("data"),
                shortcut: folder.join("RustySeek.lnk"),
                hive: Hive::User,
                key: format!(r"Software\RustySeek setup test {name} {}", std::process::id()),
            };
            Self(folder, places)
        }

        fn files(&self) -> Vec<String> {
            let mut all: Vec<String> =
                fs::read_dir(&self.1.programs).unwrap().map(|file| file.unwrap().file_name().into_string().unwrap()).collect();
            all.sort();
            all
        }
    }

    impl Drop for Pc {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
            let _ = remove_key(Hive::User, &self.1.key);
        }
    }

    const FILES: &[(&str, &[u8])] = &[(APP, b"app"), (SERVICE_PROGRAM, b"service"), (SETUP, b"setup"), (LICENSES, b"text")];

    #[test]
    fn everything_comes_and_goes() {
        let (pc, system) = (Pc::new("whole"), Fake::default());
        let places = &pc.1;
        assert_eq!(installed_version(places), None);
        install(places, FILES, "1.2.3", &system, &|_| {}).unwrap();
        assert_eq!(system.log.take(), ["data", "close", "stop", "install", "start", "shortcut"]);
        assert_eq!((installed_version(places).as_deref(), pc.files().len()), (Some("1.2.3"), 4));
        let run = Key::open(Hive::User, &places.run_key()).unwrap().unwrap();
        assert_eq!(run.text(NAME).unwrap().unwrap(), format!("\"{}\" --hidden", places.app().display()));
        // The same again as an update.
        install(places, &[(APP, b"new app"), (SERVICE_PROGRAM, b"service"), (SETUP, b"setup")], "1.3", &system, &|_| {}).unwrap();
        assert_eq!((installed_version(places).unwrap().as_str(), fs::read(places.app()).unwrap()), ("1.3", b"new app".to_vec()));
        assert_eq!(pc.files().len(), 4, "nothing of the version before is left");
        system.log.take();
        assert_eq!(remove(places, &system, &|_| {}), Left::default());
        assert_eq!(system.log.take(), ["close", "forget", "stop", "remove"]);
        assert!(!places.programs.exists() && !places.shortcut.exists() && installed_version(places).is_none());
        assert_eq!(run.text(NAME).unwrap(), None);
        // And once more, when there is nothing left.
        assert_eq!(remove(places, &system, &|_| {}), Left::default());
    }

    #[test]
    fn somebody_else_can_remove_it_but_not_the_settings() {
        let pc = Pc::new("other");
        install(&pc.1, FILES, "1", &Fake::default(), &|_| {}).unwrap();
        let left = remove(&pc.1, &Fake { refuse: "forget", ..Fake::default() }, &|_| {});
        assert_eq!(left, Left { things: Vec::new(), has_settings: true });
        assert!(!pc.1.programs.exists());
    }

    #[test]
    fn a_failed_installation_leaves_nothing() {
        for refuse in ["data", "close", "stop", "install", "start", "shortcut"] {
            let (pc, system) = (Pc::new(refuse), Fake { refuse, ..Fake::default() });
            let why = install(&pc.1, FILES, "1", &system, &|_| {}).unwrap_err();
            // What cannot be stopped at first cannot be stopped afterwards either.
            let end = if refuse == "stop" { "The service still runs" } else { "Everything has been undone" };
            assert!(why.contains("refused by the test") && why.contains(end), "{why}");
            assert!(!system.log.take().contains(&"forget".into()), "what the user had before stays");
            assert!(!pc.1.programs.exists() && !pc.1.shortcut.exists() && installed_version(&pc.1).is_none());
        }
    }

    #[test]
    fn a_failed_update_keeps_the_version_before() {
        for refuse in ["data", "close", "stop", "install", "start", "shortcut"] {
            let pc = Pc::new(&format!("update {refuse}"));
            install(&pc.1, FILES, "1", &Fake::default(), &|_| {}).unwrap();
            let system = Fake { refuse, ..Fake::default() };
            let new: Vec<(&str, &[u8])> = FILES.iter().map(|(name, _)| (*name, &b"new"[..])).collect();
            let why = install(&pc.1, &new, "2", &system, &|_| {}).unwrap_err();
            assert!(why.contains("refused by the test"), "{why}");
            // The service cannot come back if it is what does not work.
            assert_eq!(why.contains("is still there"), !["install", "start"].contains(&refuse), "{why}");
            let log = system.log.take();
            assert!(log.contains(&"install".into()) && (log.contains(&"start".into()) || refuse == "install"), "{log:?}");
            assert_eq!((installed_version(&pc.1).as_deref(), pc.files().len()), (Some("1"), 4), "{refuse}");
            for (name, bytes) in FILES {
                assert_eq!(fs::read(pc.1.programs.join(name)).unwrap(), *bytes, "{refuse}: {name}");
            }
        }
    }

    /// The disk is full, or something is in the way.
    #[test]
    fn nothing_is_stopped_before_all_new_files_are_there() {
        let (pc, system) = (Pc::new("full"), Fake::default());
        install(&pc.1, FILES, "1", &system, &|_| {}).unwrap();
        system.log.take();
        fs::create_dir(with_end(&pc.1.programs.join(SETUP), ".new")).unwrap();
        let why = install(&pc.1, FILES, "2", &system, &|_| {}).unwrap_err();
        assert!(why.contains("cannot be written") && why.contains("is still there"), "{why}");
        assert_eq!(system.log.take(), ["data", "install", "start"], "which does nothing if it runs");
        fs::remove_dir(with_end(&pc.1.programs.join(SETUP), ".new")).unwrap();
        assert_eq!(pc.files().len(), 4);
    }

    #[test]
    fn running_programs_do_not_stand_in_the_way() {
        let (pc, system) = (Pc::new("running"), Fake::default());
        let places = &pc.1;
        // A program that runs, which can be renamed but not replaced.
        let ping = known_folder(Known::Windows).unwrap().join(r"System32\ping.exe");
        install(places, &[(APP, &fs::read(ping).unwrap()), (SERVICE_PROGRAM, b"service")], "1", &system, &|_| {}).unwrap();
        let mut child =
            std::process::Command::new(places.app()).args(["-n", "60", "127.0.0.1"]).stdout(std::process::Stdio::null()).spawn().unwrap();
        system.log.take();
        install(places, FILES, "2", &system, &|_| {}).unwrap();
        assert_eq!(fs::read(places.app()).unwrap(), b"app");
        assert!(system.log.take().contains(&"later rustyseek.exe.old0".into()));
        assert_eq!(pc.files(), [LICENSES, SERVICE_PROGRAM, SETUP, APP, "rustyseek.exe.old0"].map(String::from));
        // It is still running, so it goes when Windows starts again.
        assert_eq!(remove(places, &system, &|_| {}), Left::default());
        let log = system.log.take();
        assert!(log.ends_with(&["later rustyseek.exe.old0".into(), "later programs".into()]), "{log:?}");
        assert_eq!(pc.files(), ["rustyseek.exe.old0"]);
        // Out of the way if possible. This time it runs under its own name.
        fs::rename(places.programs.join("rustyseek.exe.old0"), places.app()).unwrap();
        let system = Fake { waste: Some(pc.0.join("waste")), ..Fake::default() };
        assert_eq!(remove(places, &system, &|_| {}), Left::default());
        assert!(!places.programs.exists() && pc.0.join("waste").join(APP).exists());
        assert!(system.log.take().ends_with(&["later rustyseek.exe".into(), "later waste".into()]));
        child.kill().unwrap();
        child.wait().unwrap();
    }

    #[test]
    fn the_files_of_others_stay() {
        let (pc, system) = (Pc::new("others"), Fake::default());
        install(&pc.1, FILES, "1", &system, &|_| {}).unwrap();
        fs::write(pc.1.programs.join("my notes.txt"), "mine").unwrap();
        let left = remove(&pc.1, &system, &|_| {}).things;
        assert!(left.len() == 1 && left[0].contains("other files"), "{left:?}");
        assert_eq!(pc.files(), ["my notes.txt"]);
    }

    /// Installed again before Windows has started anew.
    #[test]
    fn a_new_installation_is_not_deleted_at_the_next_start() {
        let (pc, system) = (Pc::new("again"), Fake::default());
        let ping = known_folder(Known::Windows).unwrap().join(r"System32\ping.exe");
        install(&pc.1, &[(APP, &fs::read(ping).unwrap()), (SERVICE_PROGRAM, b"service")], "1", &system, &|_| {}).unwrap();
        let mut child =
            std::process::Command::new(pc.1.app()).args(["-n", "60", "127.0.0.1"]).stdout(std::process::Stdio::null()).spawn().unwrap();
        assert_eq!(remove(&pc.1, &system, &|_| {}), Left::default());
        let later: Vec<String> = system.log.take().iter().filter_map(|line| line.strip_prefix("later ").map(String::from)).collect();
        install(&pc.1, FILES, "1", &system, &|_| {}).unwrap();
        assert!(!later.is_empty() && !later.iter().any(|name| FILES.iter().any(|(own, _)| own == name)), "{later:?}");
        child.kill().unwrap();
        child.wait().unwrap();
    }

    #[test]
    fn a_folder_that_somebody_has_prepared_is_not_followed() {
        let (pc, system) = (Pc::new("trap"), Fake::default());
        fs::create_dir_all(pc.1.data.join("somebody's files")).unwrap();
        let left = remove(&pc.1, &system, &|_| {}).things;
        assert!(left.len() == 1 && pc.1.data.join("somebody's files").exists(), "{left:?}");
    }
}
