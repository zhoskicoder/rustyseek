//! `rustyseek --measure FILE` types into its own window, opens and closes it, writes how long everything
//! took into a file, and ends.
//!
//! A keystroke is measured from the moment the text box gets the letter until the window with the
//! results has been drawn: the question to the service, its search, the answer and the drawing. The
//! hotkey is measured from the message that Windows sends for it until the window has been drawn, and until
//! Windows has put it on the screen. That depends on how often Windows makes a new picture, which is far less
//! often while no monitor is switched on.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use rustyseek_gui::Ui;

/// Words, filters, a typing mistake, and names that do not exist.
const TEXTS: [&str; 20] = [
    "report",
    "invoice 2024",
    "e",
    "budget final",
    "screenshot",
    "отчёт",
    "setup.exe",
    "ext:pdf report",
    "holiday photo",
    "kernel32",
    "readme.md",
    "meeting notes",
    "size:>1mb config",
    "main.rs",
    "документы",
    "*.docx",
    "kind:picture summer",
    "reprot",
    "thumbs",
    r"album\pro",
];
const TIMES_SHOWN: usize = 25;

#[derive(Debug)]
enum Stage {
    Typing { text: usize, letter: usize },
    Showing { time: usize },
}

pub struct Measure {
    file: PathBuf,
    stage: Stage,
    /// Since when something is being waited for.
    since: Option<Instant>,
    keys: Vec<Duration>,
    /// How much of that was the search in the service, and the drawing.
    searches: Vec<Duration>,
    drawings: Vec<Duration>,
    /// How many results there were after each keystroke. Finding nothing would be easy.
    results: Vec<u64>,
    draws: Vec<Duration>,
    shows: Vec<Duration>,
}

impl Measure {
    pub fn new(file: PathBuf) -> Self {
        let stage = Stage::Typing { text: 0, letter: 0 };
        Self {
            file,
            stage,
            since: None,
            keys: Vec::new(),
            searches: Vec::new(),
            drawings: Vec::new(),
            results: Vec::new(),
            draws: Vec::new(),
            shows: Vec::new(),
        }
    }

    /// Called when the window has been drawn with all results for what was typed.
    pub fn painted(&mut self, results: u64, search: Duration, drawing: Duration) {
        if let (Stage::Typing { .. }, Some(since)) = (&self.stage, self.since.take_if(|_| matches!(self.stage, Stage::Typing { .. }))) {
            self.keys.push(since.elapsed());
            self.results.push(results);
            self.searches.push(search);
            self.drawings.push(drawing);
        }
    }

    /// Called when the window has been opened and drawn.
    pub fn shown(&mut self, ui: &Ui) {
        if let Some(since) = self.since.take() {
            self.draws.push(since.elapsed());
            ui.wait_for_screen();
            self.shows.push(since.elapsed());
        }
    }

    /// Does the next thing. Returns how many milliseconds to wait before the one after it, or `None` at the
    /// end.
    pub fn step(&mut self, ui: &Ui, entries: u64) -> Option<u32> {
        const PAUSE: u32 = 40;
        if self.since.is_some_and(|since| since.elapsed() < Duration::from_secs(5)) {
            return Some(PAUSE);
        }
        match &mut self.stage {
            Stage::Typing { text, letter } => {
                let Some(all) = TEXTS.get(*text) else {
                    self.stage = Stage::Showing { time: 0 };
                    return Some(PAUSE);
                };
                let Some(next) = all.chars().nth(*letter) else {
                    (*text, *letter) = (*text + 1, 0);
                    ui.set_text("");
                    return Some(PAUSE);
                };
                *letter += 1;
                self.since = Some(Instant::now());
                ui.type_character(next);
                Some(PAUSE)
            }
            Stage::Showing { time } => {
                if *time == TIMES_SHOWN {
                    self.write(ui, entries);
                    return None;
                }
                // If another window has come to the front, the first time only brings this one back.
                if !ui.is_visible() {
                    self.since = Some(Instant::now());
                    *time += 1;
                }
                ui.press_hotkey();
                Some(4 * PAUSE)
            }
        }
    }

    fn write(&self, ui: &Ui, entries: u64) {
        let line = |name: &str, times: &[Duration]| {
            let mut times: Vec<f64> = times.iter().map(|time| time.as_secs_f64() * 1e3).collect();
            times.sort_by(f64::total_cmp);
            let at =
                |share: f64| times.get(((times.len() as f64 * share) as usize).min(times.len().saturating_sub(1))).unwrap_or(&f64::NAN);
            format!("{name}: {} times, median {:.1} ms, 95% {:.1} ms, longest {:.1} ms\n", times.len(), at(0.5), at(0.95), at(1.0))
        };
        let mut results = self.results.clone();
        results.sort_unstable();
        let empty = results.iter().filter(|count| **count == 0).count();
        let results = format!("results: median {}, none after {empty} keystrokes\n", results.get(results.len() / 2).unwrap_or(&0));
        ui.wait_for_screen();
        let since = Instant::now();
        (0..20).for_each(|_| ui.wait_for_screen());
        let pictures = format!("Windows makes a new picture every {:.1} ms\n", since.elapsed().as_secs_f64() * 1e3 / 20.0);
        let memory = format!("memory of the window: {:?}\n", rustyseek_win::memory());
        let text = format!(
            "{entries} files and folders\n{}{}{}{results}{}{}{pictures}{memory}",
            line("keystroke to results drawn", &self.keys),
            line("  of that the search in the service", &self.searches),
            line("  of that the drawing", &self.drawings),
            line("hotkey to window drawn", &self.draws),
            line("hotkey to window on the screen", &self.shows)
        );
        if let Err(error) = std::fs::write(&self.file, text) {
            rustyseek_gui::message_box("RustySeek", &format!("cannot write {}: {error}", self.file.display()), true);
        }
    }
}
