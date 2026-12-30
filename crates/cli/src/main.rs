//! `rsk`, the command-line side of RustySeek: builds, searches, checks and measures the index.
#![forbid(unsafe_code)]

mod args;
mod bench;
mod data;
mod live;
mod show;
mod verify;
mod watch;

use std::borrow::Borrow;
use std::io::{ErrorKind, IsTerminal, Write};
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::time::{Duration, Instant};

use rustyseek_core::{Catalog, Options, Query, Sort, Source, VolumeIndex};
use rustyseek_indexer::{Progress, file_for, index_volume, unix_now};
use rustyseek_win::{Kind, Volume, WindowsZone};

use args::Args;
use show::{Out, bytes, count, millis, printable};

const HELP: &str = concat!(
    "RustySeek ",
    env!("CARGO_PKG_VERSION"),
    " - finds files by name on every disk

  rsk drives                    Show every drive and how it can be indexed
  rsk index [C: D: ...]         Index all internal and USB drives, or only the ones named
      --network                   include network drives
      --folders                   list folders even where the NTFS file table is available
  rsk search WORDS [FILTERS]    Search the index
  rsk list                      Browse everything
      -n COUNT                    results to show (default 20)
      --skip COUNT                results to skip
      --sort name|size|date|disk  order (search ranks by relevance, list by name)
      --reverse                   opposite order
      --no-hidden                 leave out hidden and system files
      --exact                     no typo-tolerant matches
  rsk shell                     Load the index once, then search as often as you like
  rsk watch [C: D: ...]         Keep the index up to date while the drives change, and search it
      --log                       show every change
      --network, --folders        as for 'index'
  rsk unreadable [C: ...]       List folders and records that could not be read
  rsk stats                     Index and memory size
  rsk verify [C: ...]           Compare the index with the actual folders
  rsk bench                     Measure search speed (see 'rsk bench --help')
  rsk clear                     Delete the saved index

Words:   annual report  \"exactly this\"  *.pdf  img_????.jpg  folder\\name  !without
Filters: ext:pdf,docx  kind:picture  size:>100mb  modified:today  disk:D
In PowerShell, put filters containing < or > in quotes: rsk search \"size:>100mb\"
"
);

fn main() -> ExitCode {
    // An argument that is not text cannot mean anything here, and is refused or not found like any other.
    let mut arguments: Vec<String> = std::env::args_os().skip(1).map(|argument| argument.to_string_lossy().into()).collect();
    let command = if arguments.is_empty() { "help".into() } else { arguments.remove(0) };
    let args = Args::new(arguments);
    let mut out = Out::new();
    let result = match command.as_str() {
        "drives" => drives(args, &mut out),
        "index" => index(args, &mut out),
        "search" => search(args, &mut out, Sort::Relevance),
        "list" => search(args, &mut out, Sort::Name),
        "shell" => shell(args, &mut out),
        "watch" => watch::run(args, &mut out),
        "unreadable" => unreadable(args, &mut out),
        "stats" => stats(args, &mut out),
        "verify" => verify::run(args, &mut out),
        "bench" => bench::run(args, &mut out),
        "clear" => clear(args, &mut out),
        "help" | "--help" | "-h" | "/?" => {
            out.line(HELP);
            Ok(())
        }
        other => Err(format!("unknown command '{other}'; 'rsk help' lists the commands")),
    };
    let result = result.and(out.finish());
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("rsk: {message}");
            ExitCode::FAILURE
        }
    }
}

fn drives(args: Args, out: &mut Out) -> Result<(), String> {
    args.none_left()?;
    let elevated = rustyseek_win::is_elevated();
    for volume in list_volumes()? {
        let place = volume.mounts.first().map_or("(no letter)", |m| m.as_str());
        let hardware = match (volume.device.bus, volume.device.seeks) {
            (Some(bus), Some(true)) => format!("{bus:?} hard disk"),
            (Some(bus), Some(false)) => format!("{bus:?} SSD"),
            (Some(bus), None) => format!("{bus:?}"),
            _ => format!("{:?}", volume.kind),
        };
        match &volume.details {
            Ok(d) => {
                let method = match skip_reason(&volume, false) {
                    Some(reason) => format!("skipped: {reason}"),
                    None if d.file_system == "NTFS" && elevated => "reads the NTFS file table".into(),
                    None if d.file_system == "NTFS" => {
                        "reads the NTFS file table when run as administrator, otherwise lists folders".into()
                    }
                    None => "lists folders".into(),
                };
                out.line(&format!(
                    "{place:<12} {:<6} {:<18} {:>10} used of {:>10}  {:<16} {method}",
                    d.file_system,
                    hardware,
                    // With a quota, the size can be less than what is free on the whole drive.
                    bytes(d.size.saturating_sub(d.free)),
                    bytes(d.size),
                    d.label
                ));
            }
            Err(reason) => out.line(&format!("{place:<12} {hardware:<25} skipped: {reason}")),
        }
    }
    Ok(())
}

fn list_volumes() -> Result<Vec<Volume>, String> {
    rustyseek_win::volumes().map_err(|e| format!("cannot list the drives: {e}"))
}

/// The drives to index: those that somebody asked for, or all that make sense.
fn choose(volumes: Vec<Volume>, wanted: &[String], network: bool) -> Result<Vec<Volume>, String> {
    let is_at = |volume: &Volume, wanted: &str| volume.mounts.iter().any(|mount| mount.eq_ignore_ascii_case(wanted));
    if let Some(missing) = wanted.iter().find(|wanted| !volumes.iter().any(|volume| is_at(volume, wanted))) {
        return Err(format!("{missing} is not a connected drive"));
    }
    let mut chosen = Vec::new();
    for volume in volumes {
        if !wanted.is_empty() && !wanted.iter().any(|wanted| is_at(&volume, wanted)) {
            continue;
        }
        match skip_reason(&volume, network) {
            Some(reason) if !wanted.is_empty() => return Err(format!("{}: {reason}", volume.mounts[0])),
            Some(_) => {}
            None => chosen.push(volume),
        }
    }
    if chosen.is_empty() { Err("there is no drive to index".into()) } else { Ok(chosen) }
}

/// Why a volume is not indexed unless asked for.
fn skip_reason(volume: &Volume, network: bool) -> Option<String> {
    match &volume.details {
        Err(reason) => Some(reason.clone()),
        Ok(_) => kind_to_skip(&volume.mounts, volume.kind, network).map(String::from),
    }
}

/// The part of [`skip_reason`] that is known without asking the drive.
fn kind_to_skip(mounts: &[String], kind: Kind, network: bool) -> Option<&'static str> {
    match kind {
        _ if mounts.is_empty() => Some("no drive letter, so its files cannot be opened"),
        Kind::Network if !network => Some("network drive; add --network to include it"),
        Kind::Optical => Some("optical disc"),
        _ => None,
    }
}

fn index(mut args: Args, out: &mut Out) -> Result<(), String> {
    let network = args.flag("--network");
    let folders_only = args.flag("--folders");
    let wanted = args.drives()?;
    let volumes = choose(list_volumes()?, &wanted, network)?;
    let folder = data::folder_for_writing()?;
    let is_ntfs = |volume: &Volume| volume.details.as_ref().is_ok_and(|d| d.file_system == "NTFS");
    if !folders_only && volumes.iter().any(is_ntfs) && !rustyseek_win::is_elevated() {
        eprintln!("Without administrator rights every folder has to be listed. That can take many minutes on a hard disk.");
        eprintln!("As administrator, 'rsk index' reads the NTFS file table instead. Ctrl+C stops it at any time.");
    }

    let progress: Vec<Progress> = volumes.iter().map(|_| Progress::default()).collect();
    let finished = AtomicBool::new(false);
    let outcomes: Vec<Result<String, String>> = std::thread::scope(|scope| {
        let work: Vec<_> = volumes
            .iter()
            .zip(&progress)
            .map(|(volume, progress)| scope.spawn(|| index_and_save(volume, folders_only, progress, &folder)))
            .collect();
        scope.spawn(|| report_progress(&volumes, &progress, &finished));
        let outcomes = work.into_iter().map(|w| w.join().unwrap_or(Err("the scan stopped unexpectedly".into()))).collect();
        finished.store(true, Relaxed);
        outcomes
    });
    let (mut is_saved, mut failed) = (false, false);
    for (volume, outcome) in volumes.iter().zip(outcomes) {
        match outcome {
            Ok(summary) => {
                is_saved = true;
                out.line(&summary);
            }
            Err(reason) => {
                failed = true;
                out.line(&format!("{}  not indexed: {reason}", volume.mounts[0]));
            }
        }
    }
    if is_saved {
        let peak = rustyseek_win::memory().peak_working_set as u64;
        out.line(&format!("Saved in {}. Peak memory while indexing: {}.", folder.display(), bytes(peak)));
    }
    if failed { Err("some drives could not be indexed".into()) } else { Ok(()) }
}

fn index_and_save(volume: &Volume, folders_only: bool, progress: &Progress, folder: &std::path::Path) -> Result<String, String> {
    let outcome = index_volume(volume, folders_only, progress)?;
    let started = Instant::now();
    let index = &outcome.index;
    let size = rustyseek_core::store::save(index, &file_for(folder, &index.meta.id)).map_err(|e| format!("cannot save the index: {e}"))?;
    let folders = index.dir_count() - 1;
    let files = index.len() - 1 - folders;
    let mut text = format!(
        "{}  {} files and {} folders {} in {:.2} s; saved {} in {:.2} s",
        index.meta.mount,
        count(files as u64),
        count(folders as u64),
        method(index),
        outcome.elapsed.as_secs_f64(),
        bytes(size),
        started.elapsed().as_secs_f64(),
    );
    if let Some(reason) = &outcome.fallback {
        text += &format!("\n      Listed folders because {reason}.");
    }
    if !index.meta.unreadable.is_empty() {
        text += &format!("\n      {} items could not be read; 'rsk unreadable' lists them.", count(index.meta.unreadable.len() as u64));
    }
    Ok(text)
}

fn method(index: &VolumeIndex) -> &'static str {
    match index.meta.source {
        Source::Mft => "from the NTFS file table",
        Source::Folders => "by listing folders",
    }
}

/// Keeps one line up to date with the state of every drive until the work is finished.
fn report_progress(volumes: &[Volume], progress: &[Progress], finished: &AtomicBool) {
    let mut screen = std::io::stderr();
    if !screen.is_terminal() {
        return;
    }
    let mut width = 0;
    while !finished.load(Relaxed) {
        let parts: Vec<String> = volumes
            .iter()
            .zip(progress)
            .map(|(volume, progress)| {
                let share = progress.fraction().map_or(String::new(), |f| format!("{:3.0}%  ", f * 100.0));
                format!("{} {share}{} found", volume.mounts[0], count(progress.entries()))
            })
            .collect();
        let line = parts.join("   ");
        width = width.max(line.chars().count());
        let _ = write!(screen, "\r{line:<width$}");
        let _ = screen.flush();
        std::thread::sleep(Duration::from_millis(100));
    }
    let _ = write!(screen, "\r{:width$}\r", "");
}

fn options(args: &mut Args, sort: Sort) -> Result<Options, String> {
    Ok(Options {
        limit: args.number("-n")?.unwrap_or(20),
        offset: args.number("--skip")?.unwrap_or(0),
        sort: match args.value("--sort")?.as_deref() {
            None => sort,
            Some("relevance") => Sort::Relevance,
            Some("name") => Sort::Name,
            Some("size") => Sort::Size,
            Some("date") => Sort::Modified,
            Some("disk") => Sort::Disk,
            Some(other) => return Err(format!("cannot sort by '{other}'; choose name, size, date or disk")),
        },
        reverse: args.flag("--reverse"),
        show_hidden: !args.flag("--no-hidden"),
        similar: !args.flag("--exact"),
        now: unix_now() as u32,
        deadline: None,
    })
}

fn search(mut args: Args, out: &mut Out, sort: Sort) -> Result<(), String> {
    let options = options(&mut args, sort)?;
    let text = args.text()?;
    if text.is_empty() && sort == Sort::Relevance {
        return Err("type something to search for, or use 'rsk list' to browse".into());
    }
    let started = Instant::now();
    let catalog = data::load()?;
    let loaded = started.elapsed();
    search_for(&catalog, &text, &options, |line| out.line(line));
    out.line(&format!("Loading the index took {} ms.", millis(loaded)));
    Ok(())
}

/// Searches, and calls `line` with each line of the answer.
fn search_for<V: Borrow<VolumeIndex>>(catalog: &Catalog<V>, text: &str, options: &Options, mut line: impl FnMut(&str)) {
    let started = Instant::now();
    let query = Query::parse(text, unix_now(), &WindowsZone);
    let results = catalog.search(&query, options);
    let elapsed = started.elapsed();
    for note in &query.notes {
        line(&format!("Ignored: {note}"));
    }
    let exact = results.total.saturating_sub(options.offset as u64);
    for (i, hit) in results.hits.iter().enumerate() {
        if results.similar > 0 && i as u64 == exact {
            line("Similar names:");
        }
        line(&show::hit(catalog.volume(hit), hit.entry));
    }
    let mut summary = format!("{} found", count(results.total));
    if results.similar > 0 {
        summary += &format!(", and {} similar names", count(results.similar));
    }
    line(&format!("{summary} in {} ms among {} files and folders.", millis(elapsed), count(catalog.len() as u64)));
}

fn shell(mut args: Args, out: &mut Out) -> Result<(), String> {
    let options = options(&mut args, Sort::Relevance)?;
    args.none_left()?;
    let started = Instant::now();
    let catalog = data::load()?;
    out.line(&format!(
        "{} files and folders ready in {} ms. Type to search; an empty line ends.",
        count(catalog.len() as u64),
        millis(started.elapsed())
    ));
    loop {
        out.flush();
        let _ = write!(std::io::stderr(), "\nrsk> ");
        let Some(line) = next_line(out)?.filter(|line| !line.trim().is_empty()) else { return Ok(()) };
        search_for(&catalog, &line, &Options { now: unix_now() as u32, ..options.clone() }, |line| out.line(line));
    }
}

/// The next line that somebody types, or `None` at the end.
fn next_line(out: &mut Out) -> Result<Option<String>, String> {
    loop {
        out.flush();
        let mut line = String::new();
        match std::io::stdin().read_line(&mut line) {
            Ok(0) => return Ok(None),
            Ok(_) => return Ok(Some(line)),
            Err(error) if error.kind() == ErrorKind::InvalidData => out.line("This is not text. Please try again."),
            Err(error) => return Err(format!("cannot read what was typed: {error}")),
        }
    }
}

fn unreadable(args: Args, out: &mut Out) -> Result<(), String> {
    let wanted = args.drives()?;
    let catalog = data::load()?;
    let mut total = 0;
    for volume in data::choose(&catalog, &wanted)? {
        for item in &volume.meta.unreadable {
            out.line(&format!("{}  ({})", printable(&item.path), item.reason));
        }
        total += volume.meta.unreadable.len() as u64;
    }
    out.line(&format!("{} items could not be read.", count(total)));
    Ok(())
}

fn stats(args: Args, out: &mut Out) -> Result<(), String> {
    args.none_left()?;
    let started = Instant::now();
    let catalog = data::load()?;
    let loaded = started.elapsed();
    let mut heap = 0;
    for v in &catalog.volumes {
        let folders = v.dir_count() - 1;
        heap += v.heap_bytes();
        let zone = &WindowsZone;
        out.line(&format!(
            "{}  {} files and {} folders, indexed {} {}, up to date as of {}; names average {:.1} bytes, {} in memory",
            v.meta.mount,
            count((v.len() - 1 - folders) as u64),
            count(folders as u64),
            show::date(v.meta.scanned_at, zone),
            method(v),
            show::date(v.meta.current_at, zone),
            v.name_bytes() as f64 / v.len() as f64 - 1.0,
            bytes(v.heap_bytes() as u64),
        ));
    }
    let memory = rustyseek_win::memory();
    let entries = catalog.len().max(1);
    out.line(&format!("{} files and folders loaded in {} ms", count(catalog.len() as u64), millis(loaded)));
    out.line(&format!("Index:   {} ({} bytes per entry)", bytes(heap as u64), heap / entries));
    out.line(&format!(
        "Process: {} private, {} working set, {} at its peak",
        bytes(memory.private as u64),
        bytes(memory.working_set as u64),
        bytes(memory.peak_working_set as u64)
    ));
    Ok(())
}

fn clear(args: Args, out: &mut Out) -> Result<(), String> {
    args.none_left()?;
    out.line(&data::clear()?);
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::fs;

    use rustyseek_core::store;
    use rustyseek_win::{Details, Device};

    use super::*;

    /// A folder plays the part of a USB stick that is pulled out while it is being listed.
    #[test]
    fn a_drive_that_disappears_does_not_cost_its_index() {
        let folder = std::env::temp_dir().join(format!("rustyseek-pulled-{}", std::process::id()));
        let _ = fs::remove_dir_all(&folder);
        let (stick, saved) = (folder.join("stick"), folder.join("saved"));
        fs::create_dir_all(&saved).unwrap();
        fs::create_dir_all(stick.join("photos")).unwrap();
        ["a.jpg", "b.jpg", r"photos\c.jpg"].iter().for_each(|name| fs::write(stick.join(name), b"1").unwrap());
        let volume = Volume {
            id: "stick".into(),
            mounts: vec![format!("{}\\", stick.display())],
            kind: Kind::Removable,
            device: Device::default(),
            details: Ok(Details { file_system: "exFAT".into(), ..Details::default() }),
        };
        index_and_save(&volume, false, &Progress::default(), &saved).unwrap();
        let entries = || store::load(&file_for(&saved, "stick")).unwrap().len() - 1;
        assert_eq!(entries(), 4);
        fs::remove_dir_all(&stick).unwrap();
        let again = index_and_save(&volume, false, &Progress::default(), &saved);
        let left = entries();
        fs::remove_dir_all(&folder).unwrap();
        assert!(again.is_err() && left == 4, "{left} entries are left of 4, and rsk says: {again:?}");
    }
}
