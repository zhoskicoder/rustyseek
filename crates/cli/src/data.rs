//! Where the index is kept.
//!
//! An index built with administrator rights lists every file on the PC, so it goes into a folder
//! that only administrators can open. An index built without them contains only what the user can
//! see anyway and goes into the user's own profile.

use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, channel};
use std::time::{Duration, Instant};

use rustyseek_core::{Catalog, VolumeIndex, store};
use rustyseek_indexer::{EXTENSION, file_for};
use rustyseek_win::{Details, Place, is_elevated, is_service_running};

use crate::show::printable;

/// How long to wait for what the drives say about themselves.
const A_MOMENT: Duration = Duration::from_secs(1);
/// What an interrupted program can leave behind; see [`store::save`].
const UNFINISHED: &str = "tmp";

/// The folder of administrators, or that of the user.
fn data_folder(of_administrators: bool) -> Result<PathBuf, String> {
    // A user can change this for their own programs. So an administrator checks what is there.
    let (variable, what) = if of_administrators { ("ProgramData", "shared") } else { ("LOCALAPPDATA", "user") };
    let base = std::env::var_os(variable).ok_or(format!("Windows does not say where {what} data belongs"))?;
    Ok(PathBuf::from(base).join("RustySeek"))
}

/// The installed service uses the same files as an administrator. Each of them is always complete, so the
/// worst that can happen is that one replaces the work of the other.
fn mention_service() {
    /// Also known to the installer.
    const SERVICE: &str = "RustySeek";
    if is_elevated() && is_service_running(SERVICE).is_ok_and(|is_running| is_running == Some(true)) {
        eprintln!(
            "Note: the RustySeek service is running. It keeps its own index of all drives up to date and saves it in the same place."
        );
    }
}

pub fn folder_for_writing() -> Result<PathBuf, String> {
    mention_service();
    let folder = data_folder(is_elevated())?;
    let made = if is_elevated() { rustyseek_win::create_private_dir(&folder) } else { std::fs::create_dir_all(&folder) };
    made.map_err(|e| format!("cannot use {}: {e}", folder.display()))?;
    Ok(folder)
}

/// Every user may create a folder with this name before an administrator does, or a link that leads
/// elsewhere. An administrator neither believes what is in there nor deletes it.
fn folder_for_reading() -> Result<PathBuf, String> {
    let folder = data_folder(is_elevated())?;
    if is_elevated() && folder.symlink_metadata().is_ok() {
        rustyseek_win::check_private_dir(&folder).map_err(|e| format!("cannot use {}: {e}", folder.display()))?;
    }
    Ok(folder)
}

fn files(folder: &Path, extension: &str) -> Result<Vec<PathBuf>, String> {
    let listing = match std::fs::read_dir(folder) {
        Ok(listing) => listing,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(format!("cannot open {}: {e}", folder.display())),
    };
    let mut files: Vec<PathBuf> = listing.flatten().map(|e| e.path()).filter(|p| p.extension().is_some_and(|e| e == extension)).collect();
    files.sort();
    Ok(files)
}

/// Asks a drive about itself without waiting for the answer. A server that cannot be reached can
/// take a minute.
fn ask(place: &Place) -> Receiver<Result<Details, String>> {
    let (report, answer) = channel();
    let place = place.clone();
    // Without a thread there is no answer, which is dealt with below.
    let _ = std::thread::Builder::new().spawn(move || report.send(place.details()));
    answer
}

/// Loads the index of every drive that is connected now. Notices about others go to stderr.
pub fn load() -> Result<Catalog, String> {
    let places = rustyseek_win::places().map_err(|e| format!("cannot list the drives: {e}"))?;
    let folder = folder_for_reading()?;
    let mut skipped = 0;
    let mut skip = |text: String| {
        skipped += 1;
        eprintln!("{}", printable(&text));
    };
    let mut loaded = Vec::new();
    for file in files(&folder, EXTENSION)? {
        let index = match store::load(&file) {
            Ok(index) => index,
            Err(error) => {
                skip(format!("{} {error}. Run 'rsk index' to rebuild it.", file.display()));
                continue;
            }
        };
        if file != file_for(&folder, &index.meta.id) {
            skip(format!("{} is a copy of another index and is left out.", file.display()));
            continue;
        }
        match places.iter().find(|place| place.id == index.meta.id && !place.mounts.is_empty()) {
            Some(place) => loaded.push((index, place.mounts[0].clone(), ask(place))),
            None => skip(format!("{} {} is not connected; its files are left out.", index.meta.mount, index.meta.label)),
        }
    }
    let until = Instant::now() + A_MOMENT;
    let mut catalog = Catalog { volumes: Vec::new() };
    for (mut index, mount, answer) in loaded {
        match answer.recv_timeout(until.saturating_duration_since(Instant::now())) {
            Ok(Ok(details)) if index.meta.is_of(details.serial, &details.file_system) => index.meta.label = details.label,
            Ok(Ok(_)) => {
                skip(format!("{mount} has another medium in it than the one that was indexed. Run 'rsk index' to index this one."));
                continue;
            }
            Ok(Err(reason)) => {
                skip(format!("{mount} cannot be used at the moment ({reason}); its files are left out."));
                continue;
            }
            // It takes its time, so what was known about it last time has to do.
            Err(_) => {}
        }
        if mount != index.meta.mount {
            index.set_mount(mount);
        }
        catalog.volumes.push(index);
    }
    if catalog.volumes.is_empty() {
        let is_elsewhere = !is_elevated() && data_folder(true).is_ok_and(|folder| folder.exists());
        let hint = if is_elsewhere { " (Only an administrator can use the one that an administrator made.)" } else { "" };
        return Err(if skipped > 0 { "no usable index".into() } else { format!("there is no index yet; run 'rsk index' first.{hint}") });
    }
    catalog.volumes.sort_by(|a, b| a.meta.mount.cmp(&b.meta.mount));
    Ok(catalog)
}

/// The indexes of these drives, or of all.
pub fn choose<'a>(catalog: &'a Catalog, wanted: &[String]) -> Result<Vec<&'a VolumeIndex>, String> {
    let is_of = |index: &VolumeIndex, wanted: &str| index.meta.mount.eq_ignore_ascii_case(wanted);
    match wanted.iter().find(|wanted| !catalog.volumes.iter().any(|index| is_of(index, wanted))) {
        Some(missing) => Err(format!("there is no index of {missing}")),
        None => Ok(catalog.volumes.iter().filter(|index| wanted.is_empty() || wanted.iter().any(|wanted| is_of(index, wanted))).collect()),
    }
}

/// Deletes the index files, and their folder if nothing else is in it. Says what was deleted, and
/// what is left because it was made with other rights.
pub fn clear() -> Result<String, String> {
    mention_service();
    let ours = folder_for_reading()?;
    let indexes = files(&ours, EXTENSION)?;
    for file in indexes.iter().chain(&files(&ours, UNFINISHED)?) {
        std::fs::remove_file(file).map_err(|e| format!("cannot delete {}: {e}", file.display()))?;
    }
    let _ = std::fs::remove_dir(ours);
    let deleted = match indexes.len() {
        0 => "There is no saved index".to_string(),
        n => format!("Deleted the saved index of {n} drive{}", if n == 1 { "" } else { "s" }),
    };
    let other = data_folder(!is_elevated())?;
    Ok(match is_elevated() {
        // Nobody else can see what is in there.
        false if other.exists() => {
            format!("{deleted}, except for the one that an administrator made in {}. Only an administrator can delete it.", other.display())
        }
        true if files(&other, EXTENSION).is_ok_and(|files| !files.is_empty()) => {
            format!("{deleted}, except for the one in {}. Run 'rsk clear' without administrator rights to delete it.", other.display())
        }
        _ => format!("{deleted}."),
    })
}
