//! `rsk bench live` and `rsk bench edits`: how quickly changes reach the index.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use rustyseek_core::synth::{self, Random};
use rustyseek_core::{Catalog, EntryId, Facts, Options, Query, Track, VolumeIndex, flag, name};
use rustyseek_indexer::live::{Drive, Monitor, Notice, Phase, Settings};
use rustyseek_indexer::unix_now;
use rustyseek_win::WindowsZone;

use crate::args::Args;
use crate::data;
use crate::show::{Out, bytes, count, millis};
use crate::watch::{Wanted, describe};

/// How long to wait for something that should take milliseconds.
const PATIENCE: Duration = Duration::from_secs(if cfg!(test) { 10 } else { 60 });

/// Sorted times, for reading off percentiles.
struct Times(Vec<Duration>);

impl Times {
    fn new(mut times: Vec<Duration>) -> Self {
        times.sort_unstable();
        Self(times)
    }

    fn at(&self, share: f64) -> String {
        self.0.get(((self.0.len().max(1) - 1) as f64 * share) as usize).map_or("?".into(), |time| millis(*time))
    }

    fn summary(&self) -> String {
        format!("median {} ms, 95% within {} ms, slowest {} ms", self.at(0.5), self.at(0.95), self.at(1.0))
    }
}

/// How many files a search finds, without similar names.
fn found(monitor: &Monitor, text: &str) -> u64 {
    let query = Query::parse(text, unix_now(), &WindowsZone);
    let options = Options { similar: false, limit: 1, now: unix_now() as u32, ..Options::default() };
    monitor.search(|catalog| catalog.search(&query, &options).total)
}

/// Searches again and again until the number of results is right.
fn wait_until_found(monitor: &Monitor, text: &str, expected: u64) -> Result<(), String> {
    let started = Instant::now();
    while found(monitor, text) != expected {
        if started.elapsed() > PATIENCE {
            let is = found(monitor, text);
            return Err(format!("{is} results for '{text}' instead of {expected} after {} s", PATIENCE.as_secs()));
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    Ok(())
}

/// Files made for the measurement, in a folder of their own that goes away at the end.
struct Folder(PathBuf);

impl Drop for Folder {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

pub fn bench_live(mut args: Args, out: &mut Out) -> Result<(), String> {
    let folders_only = args.flag("--folders");
    let rounds = args.number("--rounds")?.unwrap_or(100);
    let burst = args.number("--burst")?.unwrap_or(10_000);
    let idle = Duration::from_secs(args.number("--idle")?.unwrap_or(30) as u64);
    args.none_left()?;

    let temp = std::env::temp_dir();
    let mount = temp.to_str().and_then(|path| path.get(..3)).filter(|mount| mount.ends_with(r":\"));
    let mount = mount.ok_or("the temporary folder is not on a drive with a letter")?.to_uppercase();
    let folder = Folder(temp.join(format!("rustyseek-live-{}", std::process::id())));
    fs::create_dir(&folder.0).map_err(|e| format!("cannot create {}: {e}", folder.0.display()))?;

    let changes = Arc::new(AtomicU64::new(0));
    let notices: Arc<Mutex<Vec<String>>> = Arc::default();
    let settings = Settings {
        drives: Box::new(Wanted { mounts: vec![mount.clone()], network: false }),
        folder: Some(data::folder_for_writing()?),
        folders_only,
        is_detailed: false,
    };
    let started = Instant::now();
    let mut monitor = Monitor::start(settings, {
        let (changes, notices) = (changes.clone(), notices.clone());
        move |mount, notice| {
            if let Notice::Changed { log, .. } = &notice {
                changes.fetch_add(log.added + log.removed + log.changed, Relaxed);
            }
            if let Some(text) = describe(mount, notice) {
                notices.lock().unwrap_or_else(PoisonError::into_inner).push(text);
            }
        }
    })
    .map_err(|e| format!("cannot watch the drives: {e}"))?;
    let report = |out: &mut Out| {
        notices.lock().unwrap_or_else(PoisonError::into_inner).drain(..).for_each(|text| out.line(&text));
        out.flush();
    };
    let drive = loop {
        report(out);
        match monitor.drives().first() {
            Some(drive) if matches!(drive.phase(), Phase::Current) => break drive.clone(),
            Some(drive) => {
                if let Phase::Trouble(why) = drive.phase() {
                    return Err(format!("{mount}: {why}"));
                }
            }
            None if started.elapsed() > PATIENCE => return Err(format!("{mount} was not found")),
            None => {}
        }
        std::thread::sleep(Duration::from_millis(5));
    };
    report(out);
    let index = drive.index().ok_or("there is no index")?;
    index.take_longest_change();
    out.line(&format!(
        "Ready after {:.1} s, with {} changes since the index was made",
        started.elapsed().as_secs_f64(),
        changes.load(Relaxed)
    ));
    out.flush();

    single_files(&monitor, &folder.0, rounds, out)?;
    many_files(&monitor, &drive, &folder.0, burst, out)?;

    let (before, applied, began) = (rustyseek_win::cpu_time(), changes.load(Relaxed), Instant::now());
    std::thread::sleep(idle);
    // Windows counts processor time in steps of 1/64 s.
    let used = (rustyseek_win::cpu_time() - before).max(Duration::from_micros(15_625));
    out.line(&format!(
        "Left alone for {:.0} s: at most {} ms of processor time ({:.2}% of one core) for {} changes made by others",
        began.elapsed().as_secs_f64(),
        millis(used),
        used.as_secs_f64() / began.elapsed().as_secs_f64() * 100.0,
        count(changes.load(Relaxed) - applied)
    ));
    let memory = rustyseek_win::memory();
    let (entries, heap) = index.read(|index| (index.len(), index.heap_bytes()));
    out.line(&format!(
        "Memory: {} for the index of {} files and folders, {} private, {} working set",
        bytes(heap as u64),
        count(entries as u64),
        bytes(memory.private as u64),
        bytes(memory.working_set as u64)
    ));
    monitor.stop();
    report(out);
    Ok(())
}

/// One file at a time, as when somebody is working.
fn single_files(monitor: &Monitor, folder: &Path, rounds: usize, out: &mut Out) -> Result<(), String> {
    let mut random = Random::new(unix_now() as u64);
    let mut times: [(Vec<Duration>, Vec<Duration>); 4] = Default::default();
    let failed = |e: std::io::Error| format!("a test file could not be changed: {e}");
    for round in 0..rounds {
        let names = ["new", "renamed"].map(|word| format!("rsk-{word}-{}-{round:04}.tmp", std::process::id()));
        let [new, renamed] = names.each_ref().map(|name| folder.join(name));
        let mut time = |which: usize, action: &dyn Fn() -> std::io::Result<()>, checks: &[(&str, u64)]| -> Result<(), String> {
            // At any point between two looks at the drive.
            std::thread::sleep(Duration::from_micros(20_000 + random.below(60_000) as u64));
            let started = Instant::now();
            action().map_err(failed)?;
            let finished = Instant::now();
            checks.iter().try_for_each(|(text, expected)| wait_until_found(monitor, text, *expected))?;
            times[which].0.push(finished - started);
            times[which].1.push(finished.elapsed());
            Ok(())
        };
        let grown = format!("{} size:>=5000", names[0]);
        time(0, &|| fs::write(&new, b"1"), &[(&names[0], 1)])?;
        time(1, &|| fs::write(&new, [b'1'; 5_000]), &[(&grown, 1)])?;
        time(2, &|| fs::rename(&new, &renamed), &[(&names[1], 1), (&names[0], 0)])?;
        time(3, &|| fs::remove_file(&renamed), &[(&names[1], 0)])?;
    }
    for (what, (own, late)) in ["written", "enlarged", "renamed", "deleted"].iter().zip(times) {
        out.line(&format!(
            "One file {what:<8} ({} times): search results are right after {}; the change itself took {} ms (median)",
            count(late.len() as u64),
            Times::new(late).summary(),
            Times::new(own).at(0.5)
        ));
    }
    out.flush();
    Ok(())
}

/// Thousands of files at once, as when unpacking an archive, while somebody is searching.
fn many_files(monitor: &Monitor, drive: &Drive, folder: &Path, files: usize, out: &mut Out) -> Result<(), String> {
    const PER_FOLDER: usize = 100;
    let id = std::process::id();
    let index = drive.index().ok_or("there is no index")?;
    let [top, moved] = ["burst", "moved"].map(|word| format!("rsk-{word}-{id}"));
    let word = format!("rsk-one-of-many-{id}-");
    let create = || -> std::io::Result<()> {
        for number in 0..files {
            let inner = folder.join(&top).join(format!("{:06}", number / PER_FOLDER));
            if number % PER_FOLDER == 0 {
                fs::create_dir_all(&inner)?;
            }
            fs::write(inner.join(format!("{word}{number:06}.tmp")), b"1")?;
        }
        Ok(())
    };
    // All inner folders begin with a zero.
    let [in_top, in_moved] = [&top, &moved].map(|name| format!(r"{name}\0"));
    let (files, folders) = (files as u64, files.div_ceil(PER_FOLDER) as u64);
    /// What it does, the action, and how many results there should be afterwards.
    type Step<'a> = (&'a str, &'a (dyn Fn() -> std::io::Result<()> + Sync), [(&'a str, u64); 3]);
    let steps: [Step; 3] = [
        ("Creating", &create, [(&in_top, folders), (&in_moved, 0), (&word, files)]),
        (
            "Moving the folder with",
            &|| fs::rename(folder.join(&top), folder.join(&moved)),
            [(&in_moved, folders), (&in_top, 0), (&word, files)],
        ),
        ("Deleting", &|| fs::remove_dir_all(folder.join(&moved)), [(&in_moved, 0), (&moved, 0), (&word, 0)]),
    ];
    for (what, action, checks) in steps {
        index.take_longest_change();
        let mut searches = Vec::new();
        let (took, late) = std::thread::scope(|scope| -> Result<(Duration, Duration), String> {
            let work = scope.spawn(|| {
                let started = Instant::now();
                action().map(|()| started.elapsed())
            });
            while !work.is_finished() {
                let started = Instant::now();
                found(monitor, "report");
                searches.push(started.elapsed());
                std::thread::sleep(Duration::from_millis(5));
            }
            let took = work.join().map_err(|_| "the work stopped unexpectedly")?.map_err(|e| format!("{what} the files failed: {e}"))?;
            let finished = Instant::now();
            checks.iter().try_for_each(|(text, expected)| wait_until_found(monitor, text, *expected))?;
            Ok((took, finished.elapsed()))
        })?;
        out.line(&format!(
            "{what} {} files took {:.2} s; the index was right {} ms later. Searches meanwhile: {}; they waited for changes {} ms at most",
            count(files),
            took.as_secs_f64(),
            millis(late),
            Times::new(searches).summary(),
            millis(index.take_longest_change())
        ));
        out.flush();
    }
    Ok(())
}

/// Changes in memory only, on a made-up index.
pub fn bench_edits(files: usize, out: &mut Out) {
    const EDITS: usize = 200_000;
    /// As many as the live updates make before searches get a turn.
    const SLICE: usize = 1_000;
    let mut index = synth::volume(files, 1);
    let heap = index.heap_bytes();
    let searches = |index: &VolumeIndex| {
        let catalog = Catalog { volumes: vec![index] };
        let words = ["report", "setup.exe", "config.json", "ext:pdf", "zzzzqqqq"];
        let time = |word: &&str| {
            let started = Instant::now();
            catalog.search(&Query::parse(word, unix_now(), &WindowsZone), &Options { similar: false, ..Options::default() });
            started.elapsed()
        };
        Times::new((0..40).flat_map(|_| words.iter().map(time).collect::<Vec<_>>()).collect()).summary()
    };
    let before = searches(&index);
    let started = Instant::now();
    index.track(Track::Names);
    out.line(&format!(
        "Preparing {} files and folders for changes: {} ms, {} of memory in addition to {}",
        count(files as u64),
        millis(started.elapsed()),
        bytes(index.heap_bytes().saturating_sub(heap) as u64),
        bytes(heap as u64)
    ));

    let mut random = Random::new(7);
    let mut known: Vec<EntryId> = index.entries().collect();
    let mut slices = Vec::new();
    for _ in 0..EDITS / SLICE {
        let started = Instant::now();
        let mut editor = index.edit();
        for _ in 0..SLICE {
            let at = random.below(known.len());
            let entry = known[at];
            let folder = editor.parent_dir(entry);
            let name = synth::file_name(&mut random);
            match random.below(10) {
                0..=3 => {
                    let size = random.number() >> 40;
                    let (flags, security) = (editor.flags(entry), 0);
                    editor.set_facts(entry, Facts { size: if flags & flag::DIR == 0 { size } else { 0 }, modified: 1, flags, security });
                }
                4..=6 => {
                    let new = editor.insert(folder, name.as_bytes(), None, Facts { size: 1, modified: 1, flags: 0, security: 0 });
                    known.extend(new.ok());
                }
                7..=8 if !editor.is_dir(entry) => {
                    editor.remove(entry);
                    known.swap_remove(at);
                }
                _ if !editor.is_dir(entry) => {
                    if let Ok(new) = editor.relocate(entry, folder, name.as_bytes()) {
                        known[at] = new;
                    }
                }
                _ => {}
            }
        }
        drop(editor);
        slices.push(started.elapsed());
    }
    let total: Duration = slices.iter().sum();
    out.line(&format!(
        "{} random changes: {:.2} microseconds each; {} at a time: {}",
        count(EDITS as u64),
        total.as_secs_f64() * 1e6 / EDITS as f64,
        count(SLICE as u64),
        Times::new(slices).summary()
    ));
    out.line(&format!("Searches before: {before}"));
    out.line(&format!("Searches after:  {}", searches(&index)));
    let started = Instant::now();
    let mut copy = index.clone();
    let copied = started.elapsed();
    copy.compact();
    out.line(&format!(
        "Dropping {} rows of deleted files: {} ms, of which copying took {} ms; searches go on meanwhile",
        count((index.rows() - copy.rows()) as u64),
        millis(started.elapsed()),
        millis(copied)
    ));
    out.line(&format!("Searches then:   {}", searches(&copy)));
    std::hint::black_box(name::display(&copy.name(1)));
}

#[cfg(test)]
mod tests {
    use rustyseek_indexer::live::Drives;
    use rustyseek_win::{Details, Device, Kind, Place, Volume};

    use super::*;

    /// A folder that plays the part of a drive.
    struct Small(String);

    impl Drives for Small {
        fn list(&self) -> std::io::Result<Vec<Place>> {
            Ok(vec![Place { id: "small".into(), mounts: vec![self.0.clone()], kind: Kind::Fixed }])
        }

        fn examine(&self, place: Place) -> Volume {
            let details = Ok(Details { label: String::new(), file_system: "exFAT".into(), size: 0, free: 0 });
            Volume { id: place.id, mounts: place.mounts, kind: place.kind, device: Device::default(), details }
        }
    }

    #[test]
    fn the_benchmark_finds_what_it_makes() {
        let folder = Folder(std::env::temp_dir().join(format!("rustyseek-live-test-{}", std::process::id())));
        fs::create_dir_all(folder.0.join("inner")).unwrap();
        let drives = Box::new(Small(format!("{}\\", folder.0.display())));
        let settings = Settings { drives, folder: None, folders_only: false, is_detailed: false };
        let monitor = Monitor::start(settings, |_, _| {}).unwrap();
        let started = Instant::now();
        let drive = loop {
            assert!(started.elapsed() < Duration::from_secs(10));
            if let Some(drive) = monitor.drives().first().filter(|drive| matches!(drive.phase(), Phase::Current)) {
                break drive.clone();
            }
            std::thread::sleep(Duration::from_millis(2));
        };
        let mut out = Out::new();
        single_files(&monitor, &folder.0.join("inner"), 5, &mut out).unwrap();
        many_files(&monitor, &drive, &folder.0.join("inner"), 1_000, &mut out).unwrap();
        assert_eq!(found(&monitor, "rsk"), 0);
        assert_eq!(drive.index().unwrap().read(|index| index.len()), 2);
    }
}
