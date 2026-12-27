//! `rsk watch`: keeps the index up to date while it is being searched, and tells what is going on.

use std::collections::BTreeMap;
use std::io::{self, BufRead, IsTerminal, Write};
use std::sync::{Arc, Mutex, PoisonError, RwLock};

use rustyseek_core::{Options, Sort};
use rustyseek_indexer::live::{Drive, Drives, Happened, Log, Monitor, Notice, Phase, Settings};
use rustyseek_indexer::unix_now;
use rustyseek_win::{Place, places};

use crate::args::Args;
use crate::show::{Out, bytes, count, millis};
use crate::{data, kind_to_skip, options, show_results};

/// The drives somebody asked for, or all that make sense.
pub struct Wanted {
    pub mounts: Vec<String>,
    pub network: bool,
}

impl Wanted {
    fn names(&self, place: &Place) -> bool {
        place.mounts.iter().any(|mount| self.mounts.iter().any(|wanted| mount.eq_ignore_ascii_case(wanted)))
    }
}

impl Drives for Wanted {
    fn list(&self) -> io::Result<Vec<Place>> {
        let is_wanted = |place: &Place| {
            (self.mounts.is_empty() || self.names(place)) && kind_to_skip(&place.mounts, place.kind, self.network).is_none()
        };
        Ok(places()?.into_iter().filter(is_wanted).collect())
    }
}

/// Several threads have something to say while somebody may be typing.
struct Console {
    has_prompt: bool,
}

impl Console {
    fn say(&self, text: &str) {
        let mut out = io::stdout().lock();
        let _ = if self.has_prompt { write!(out, "\r{text}\n{PROMPT}") } else { writeln!(out, "{text}") };
        let _ = out.flush();
    }
}

const PROMPT: &str = "rsk> ";

/// Changes of one drive so far.
#[derive(Clone, Default)]
struct Totals {
    added: u64,
    changed: u64,
    removed: u64,
}

pub fn run(mut args: Args, out: &mut Out) -> Result<(), String> {
    let network = args.flag("--network");
    let folders_only = args.flag("--folders");
    let is_detailed = args.flag("--log");
    let options = options(&mut args, Sort::Relevance)?;
    let wanted = Wanted { mounts: args.drives()?, network };
    let connected = places().map_err(|e| format!("cannot list the drives: {e}"))?;
    for mount in &wanted.mounts {
        match connected.iter().find(|place| place.mounts.iter().any(|m| m.eq_ignore_ascii_case(mount))) {
            None => out.line(&format!("{mount} is not connected. It will be followed as soon as it is.")),
            Some(place) => {
                if let Some(reason) = kind_to_skip(&place.mounts, place.kind, network) {
                    return Err(format!("{mount}: {reason}"));
                }
            }
        }
    }
    if !folders_only && !rustyseek_win::is_elevated() {
        out.line("Without administrator rights every folder has to be listed first, which can take minutes.");
    }
    out.line("Type to search. An empty line shows how far the drives are; 'exit' or Ctrl+C ends.");
    out.flush();

    let totals: Arc<Mutex<BTreeMap<String, Totals>>> = Arc::default();
    let console = Console { has_prompt: io::stdin().is_terminal() && io::stdout().is_terminal() };
    let settings = Settings { drives: Box::new(wanted), folder: Some(data::folder_for_writing()?), folders_only, is_detailed };
    let monitor = Monitor::start(settings, {
        let totals = totals.clone();
        move |mount, notice| {
            if let Notice::Changed { log, .. } = &notice {
                let mut totals = totals.lock().unwrap_or_else(PoisonError::into_inner);
                let total = totals.entry(mount.into()).or_default();
                total.added += log.added;
                total.changed += log.changed;
                total.removed += log.removed;
            }
            if let Some(text) = describe(mount, notice) {
                console.say(&text);
            }
        }
    })
    .map_err(|e| format!("cannot watch the drives: {e}"))?;
    // Whoever ends the program waits until the indexes have been saved.
    let monitor = Arc::new(RwLock::new(monitor));
    let to_stop = monitor.clone();
    rustyseek_win::before_exit(move || to_stop.write().unwrap_or_else(PoisonError::into_inner).stop())
        .map_err(|e| format!("cannot react to Ctrl+C: {e}"))?;

    for line in io::stdin().lock().lines() {
        let line = line.map_err(|e| format!("cannot read what was typed: {e}"))?;
        let monitor = monitor.read().unwrap_or_else(PoisonError::into_inner);
        match line.trim() {
            "exit" => break,
            "" => {
                let totals = totals.lock().unwrap_or_else(PoisonError::into_inner);
                for drive in monitor.drives() {
                    out.line(&state(&drive, &totals.get(drive.mount()).cloned().unwrap_or_default()));
                }
            }
            text => monitor.search(|catalog| show_results(catalog, text, &Options { now: unix_now() as u32, ..options.clone() }, out)),
        }
        out.flush();
        print!("\n{PROMPT}");
        let _ = io::stdout().flush();
    }
    monitor.write().unwrap_or_else(PoisonError::into_inner).stop();
    Ok(())
}

pub fn describe(mount: &str, notice: Notice) -> Option<String> {
    let text = match notice {
        Notice::Loaded { entries, elapsed } => {
            format!("{} files and folders loaded in {} ms; looking for what has changed since", count(entries as u64), millis(elapsed))
        }
        Notice::Scanning(why) => format!("being scanned, because {why}"),
        Notice::Scanned { entries, elapsed } => {
            format!("{} files and folders scanned in {:.1} s", count(entries as u64), elapsed.as_secs_f64())
        }
        Notice::Current { entries } => format!("up to date with {} files and folders", count(entries as u64)),
        Notice::Changed { log, .. } => return log.lines.is_some().then(|| lines(&log)),
        Notice::Saved { bytes: size, elapsed } => format!("saved {} in {:.2} s", bytes(size), elapsed.as_secs_f64()),
        Notice::Released => "closed, because Windows wants to eject, lock or format it".into(),
        Notice::Gone => "gone".into(),
        Notice::Trouble(why) => format!("trouble: {why}"),
    };
    Some(format!("{mount}  {text}"))
}

/// One line for each change, but not thousands at once.
fn lines(log: &Log) -> String {
    const MOST: usize = 40;
    let all = log.lines.as_deref().unwrap_or_default();
    let line = |happened: &Happened| match happened {
        Happened::Added(path) => format!("+ {path}"),
        Happened::Removed(path) => format!("- {path}"),
        Happened::Changed(path) => format!("~ {path}"),
        Happened::Moved(from, to) => format!("> {from}  ->  {to}"),
    };
    let mut lines: Vec<String> = all.iter().take(MOST).map(line).collect();
    if all.len() > MOST {
        lines.push(format!("  and {} more changes", count((all.len() - MOST) as u64)));
    }
    lines.join("\n")
}

fn state(drive: &Drive, totals: &Totals) -> String {
    let phase = match drive.phase() {
        Phase::Starting => "starting".into(),
        Phase::Scanning(progress) => {
            let share = progress.fraction().map_or(String::new(), |f| format!(" {:.0}%,", f * 100.0));
            format!("scanning,{share} {} found", count(progress.entries()))
        }
        Phase::CatchingUp => "catching up with what has changed".into(),
        Phase::Current => "up to date".into(),
        Phase::Trouble(why) => format!("cannot be followed: {why}"),
        Phase::Ended => "no longer followed".into(),
    };
    let index = drive.index().map_or(String::new(), |shared| {
        format!(
            "; {} files and folders, {} changes so far ({} added, {} removed, {} changed or moved)",
            count(shared.read(|index| index.len() - 1) as u64),
            count(totals.added + totals.removed + totals.changed),
            count(totals.added),
            count(totals.removed),
            count(totals.changed),
        )
    });
    format!("{}  {phase}{index}", drive.mount())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn changes_are_described_but_not_all_of_thousands() {
        let mut log = Log::detailed();
        log.lines = Some(vec![
            Happened::Added(r"C:\a".into()),
            Happened::Removed(r"C:\b".into()),
            Happened::Changed(r"C:\c".into()),
            Happened::Moved(r"C:\d".into(), r"C:\e".into()),
        ]);
        assert_eq!(lines(&log), "+ C:\\a\n- C:\\b\n~ C:\\c\n> C:\\d  ->  C:\\e");
        log.lines = Some(vec![Happened::Added("x".into()); 1_040]);
        assert!(lines(&log).ends_with("\n  and 1,000 more changes"));
        let quiet = Notice::Changed { log: Log::default(), elapsed: Default::default() };
        assert_eq!(describe(r"C:\", quiet), None);
    }
}
