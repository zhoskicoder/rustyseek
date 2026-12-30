//! What is kept on this PC between two starts: the choices of the user, and what they have opened here.
//! Both are text files in `%LOCALAPPDATA%\RustySeek`, and only this program reads them.

use std::fs;
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};
use std::time::Duration;

use rustyseek_gui::Hotkey;

const OPTIONS: &str = "settings.txt";
const HISTORY: &str = "history.txt";

pub fn folder() -> Option<PathBuf> {
    std::env::var_os("LOCALAPPDATA").map(|folder| Path::new(&folder).join("RustySeek"))
}

/// Removes everything that RustySeek has saved for this user, and nothing else that somebody may have put
/// there.
pub fn remove_all(folder: &Path) {
    /// The end of the names of indexes. `rsk` and the service save them here if they run without
    /// administrator rights.
    const INDEX: &str = "rsk";
    let is_ours = |name: &str| {
        let own = [OPTIONS, HISTORY, crate::crash::FILE];
        own.contains(&name.strip_suffix(".new").unwrap_or(name)) || Path::new(name).extension().is_some_and(|end| end == INDEX)
    };
    let Ok(listing) = fs::read_dir(folder) else { return };
    for file in listing.flatten().filter(|file| file.file_name().to_str().is_some_and(is_ours)) {
        let _ = fs::remove_file(file.path());
    }
    // Only if it is empty now.
    let _ = fs::remove_dir(folder);
}

/// Replaces a file so that there is always a complete one, even if the PC loses its power.
fn write(folder: &Path, name: &str, text: &str) -> io::Result<()> {
    fs::create_dir_all(folder)?;
    let new = folder.join(format!("{name}.new"));
    fs::write(&new, text)?;
    fs::File::options().write(true).open(&new)?.sync_all()?;
    fs::rename(new, folder.join(name))
}

/// The text of a file, which is empty if there is no such file. Another program may be looking at it just now, so
/// this tries again for a moment.
fn read(folder: &Path, name: &str) -> io::Result<String> {
    let mut tries = 0;
    loop {
        match fs::read(folder.join(name)) {
            // Whoever changes it with an editor may choose another encoding. The lines without special
            // characters can still be read.
            Ok(bytes) => return Ok(String::from_utf8_lossy(&bytes).into()),
            Err(error) if [ErrorKind::NotFound, ErrorKind::NotADirectory].contains(&error.kind()) => return Ok(String::new()),
            Err(error) if tries == 10 => return Err(error),
            Err(_) => std::thread::sleep(Duration::from_millis(30)),
        }
        tries += 1;
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Theme {
    #[default]
    System,
    Light,
    Dark,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Options {
    pub hotkey: Hotkey,
    pub theme: Theme,
    pub show_hidden: bool,
    /// Whether to start when the user signs in. The installer has made that possible.
    pub start_with_windows: bool,
    /// Whether to remember what was opened.
    pub remember: bool,
}

impl Default for Options {
    fn default() -> Self {
        Self { hotkey: Hotkey::ALT_SPACE, theme: Theme::System, show_hidden: true, start_with_windows: true, remember: true }
    }
}

const THEMES: [(&str, Theme); 3] = [("system", Theme::System), ("light", Theme::Light), ("dark", Theme::Dark)];

impl Options {
    pub fn load(folder: &Path) -> io::Result<Self> {
        read(folder, OPTIONS).map(|text| Self::parse(&text))
    }

    pub fn save(&self, folder: &Path) -> io::Result<()> {
        write(folder, OPTIONS, &self.to_text())
    }

    /// Whatever is missing or makes no sense stays as it is without a file.
    fn parse(text: &str) -> Self {
        let mut options = Self::default();
        for (key, value) in text.lines().filter_map(|line| line.split_once('=')) {
            let value = value.trim();
            let set = |place: &mut bool| match value {
                "yes" => *place = true,
                "no" => *place = false,
                _ => {}
            };
            match key.trim() {
                "shortcut" => options.hotkey = Hotkey::from_text(value).unwrap_or(options.hotkey),
                "theme" => options.theme = THEMES.iter().find(|(name, _)| *name == value).map_or(options.theme, |(_, theme)| *theme),
                "hidden files" => set(&mut options.show_hidden),
                "start with windows" => set(&mut options.start_with_windows),
                "remember" => set(&mut options.remember),
                _ => {}
            }
        }
        options
    }

    fn to_text(&self) -> String {
        let yes = |value| if value { "yes" } else { "no" };
        let theme = THEMES.iter().find(|(_, theme)| *theme == self.theme).map_or("system", |(name, _)| name);
        format!(
            "shortcut = {}\ntheme = {theme}\nhidden files = {}\nstart with windows = {}\nremember = {}\n",
            self.hotkey.to_text(),
            yes(self.show_hidden),
            yes(self.start_with_windows),
            yes(self.remember)
        )
    }
}

/// What something in the results is, and how to open it.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Target {
    /// A path in the form of `rustyseek_core::name`.
    File(Vec<u8>),
    /// See `rustyseek_gui::App::id`.
    App(String),
    /// An address such as `ms-settings:display`.
    Setting(String),
}

#[derive(Clone, Debug, PartialEq)]
pub struct Opened {
    pub target: Target,
    pub name: String,
    pub is_folder: bool,
    /// How often it was opened, where each time counts half as much after [`HALF_LIFE`].
    weight: f64,
    /// When the weight was right, in seconds since 1970.
    at: i64,
}

const HALF_LIFE: f64 = 14.0 * 24.0 * 3600.0;
/// Whatever has been used least is forgotten.
const MOST: usize = 500;

impl Opened {
    fn weight_at(&self, now: i64) -> f64 {
        self.weight * 0.5f64.powf((now - self.at).max(0) as f64 / HALF_LIFE)
    }

    /// Points on the scale of `rustyseek_core::Hit::score`. Whoever has opened something once and types a word of
    /// its name again wants it before an app that begins with this word, which takes about 300. But there are never
    /// enough points to get from the middle of a name (300) before a name that begins with the word (800).
    pub fn bonus(&self, now: i64) -> i32 {
        let weight = self.weight_at(now).powf(0.6);
        (520.0 * weight / (weight + 0.65)) as i32
    }
}

/// What was opened with this program.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct History {
    pub all: Vec<Opened>,
}

impl History {
    pub fn load(folder: &Path) -> io::Result<Self> {
        read(folder, HISTORY).map(|text| Self::parse(&text))
    }

    pub fn save(&self, folder: &Path) -> io::Result<()> {
        write(folder, HISTORY, &self.to_text())
    }

    pub fn add(&mut self, target: Target, name: &str, is_folder: bool, now: i64) {
        let before = self.all.iter().position(|opened| opened.target == target).map(|at| self.all.remove(at));
        let weight = 1.0 + before.map_or(0.0, |opened| opened.weight_at(now));
        self.all.push(Opened { target, name: name.into(), is_folder, weight, at: now });
        if self.all.len() > MOST {
            let least = (0..self.all.len()).min_by(|a, b| self.all[*a].weight_at(now).total_cmp(&self.all[*b].weight_at(now)));
            least.map(|at| self.all.remove(at));
        }
    }

    pub fn forget(&mut self, target: &Target) {
        self.all.retain(|opened| opened.target != *target);
    }

    /// The most important first.
    pub fn best(&self, now: i64) -> Vec<&Opened> {
        let mut all: Vec<&Opened> = self.all.iter().collect();
        all.sort_by(|a, b| b.weight_at(now).total_cmp(&a.weight_at(now)));
        all
    }

    /// One line each: weight, time, kind, address, name.
    fn to_text(&self) -> String {
        let mut text = String::new();
        for opened in &self.all {
            let (kind, address) = match &opened.target {
                // Names that are not proper text cannot be written; they are only forgotten.
                Target::File(path) => match std::str::from_utf8(path) {
                    Ok(path) => (if opened.is_folder { "folder" } else { "file" }, path),
                    Err(_) => continue,
                },
                Target::App(id) => ("app", id.as_str()),
                Target::Setting(address) => ("setting", address.as_str()),
            };
            if [address, &opened.name].iter().any(|part| part.contains(['\t', '\n', '\r'])) {
                continue;
            }
            text += &format!("{:.4}\t{}\t{kind}\t{address}\t{}\n", opened.weight, opened.at, opened.name);
        }
        text
    }

    fn parse(text: &str) -> Self {
        let line = |line: &str| {
            let mut parts = line.split('\t');
            let (weight, at) = (parts.next()?.parse::<f64>().ok()?, parts.next()?.parse().ok()?);
            let (kind, address, name) = (parts.next()?, parts.next()?, parts.next()?.to_string());
            let target = match kind {
                "file" | "folder" => Target::File(address.into()),
                "app" => Target::App(address.into()),
                "setting" => Target::Setting(address.into()),
                _ => return None,
            };
            let is_possible = (0.0..1e6).contains(&weight) && !address.is_empty();
            is_possible.then_some(Opened { target, name, is_folder: kind == "folder", weight, at })
        };
        Self { all: text.lines().filter_map(line).take(MOST).collect() }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const DAY: i64 = 24 * 3600;

    #[test]
    fn only_our_own_files_are_removed() {
        let folder = std::env::temp_dir().join(format!("rustyseek remove {}", std::process::id()));
        fs::create_dir_all(&folder).unwrap();
        let files = ["settings.txt", "settings.txt.new", "history.txt", "crash.txt", "C.rsk", "my settings.txt", "notes.rsk.txt"];
        files.iter().for_each(|name| fs::write(folder.join(name), "").unwrap());
        remove_all(&folder);
        let mut left: Vec<_> = fs::read_dir(&folder).unwrap().map(|file| file.unwrap().file_name()).collect();
        left.sort();
        assert_eq!(left, ["my settings.txt", "notes.rsk.txt"]);
        left.iter().for_each(|name| fs::remove_file(folder.join(name)).unwrap());
        remove_all(&folder);
        assert!(!folder.exists());
        remove_all(&folder);
    }

    #[test]
    fn options_survive_a_restart() {
        let options =
            Options { hotkey: Hotkey::COMMON[3], theme: Theme::Dark, show_hidden: false, start_with_windows: false, remember: false };
        assert_eq!(Options::parse(&options.to_text()), options);
        assert_eq!(Options::parse(&Options::default().to_text()), Options::default());
        let odd = Options::parse("theme = pink\nshortcut = Q\nhidden files=no\nremember = perhaps\n=\n\u{0}");
        assert_eq!(odd, Options { show_hidden: false, ..Options::default() });
    }

    #[test]
    fn history_survives_a_restart() {
        let mut history = History::default();
        history.add(Target::File(r"C:\Übung\отчёт.pdf".into()), "отчёт.pdf", false, 5);
        history.add(Target::App("Some.App!x".into()), "Some app", false, 6);
        history.add(Target::Setting("ms-settings:display".into()), "Display", false, 7);
        history.add(Target::File(r"C:\Übung".into()), "Übung", true, 8);
        assert_eq!(History::parse(&history.to_text()), history);
        // These cannot be kept.
        history.add(Target::File(vec![b'C', b':', b'\\', 0xED, 0xA0, 0x80]), "?", false, 9);
        history.add(Target::App("a\tb".into()), "c", false, 9);
        assert_eq!(History::parse(&history.to_text()).all.len(), 4);
        assert_eq!(History::parse("\n1\n1\t2\nNaN\t1\tfile\tx\ty\n1\t1\tother\tx\ty\n1\t1\tfile\tx\ty").all.len(), 1);
    }

    #[test]
    fn what_is_used_often_and_recently_comes_first() {
        let mut history = History::default();
        let app = |name: &str| Target::App(name.into());
        for day in 0..10 {
            history.add(app("daily, long ago"), "", false, day * DAY);
        }
        history.add(app("once, today"), "", false, 100 * DAY);
        history.add(app("twice, this week"), "", false, 95 * DAY);
        history.add(app("twice, this week"), "", false, 99 * DAY);
        let order: Vec<_> = history.best(100 * DAY).iter().map(|opened| opened.target.clone()).collect();
        assert_eq!(order, [app("twice, this week"), app("once, today"), app("daily, long ago")]);
        assert!(history.best(100 * DAY).iter().map(|opened| opened.bonus(100 * DAY)).is_sorted_by(|a, b| a >= b));
        // The clock may have been set back.
        assert!(history.all[0].bonus(-DAY) <= 520);
        history.forget(&app("once, today"));
        assert_eq!(history.all.len(), 2);
        (0..600).for_each(|i| history.add(app(&i.to_string()), "", false, 100 * DAY));
        assert!(history.all.len() == MOST && history.all.iter().any(|opened| opened.target == app("twice, this week")));
    }

    #[test]
    fn files_are_replaced_at_once() {
        let folder = std::env::temp_dir().join(format!("rustyseek store {}", std::process::id()));
        let options = Options { show_hidden: false, ..Options::default() };
        options.save(&folder).unwrap();
        options.save(&folder).unwrap();
        assert_eq!(Options::load(&folder).unwrap(), options);
        assert_eq!(History::load(&folder).unwrap(), History::default());
        assert_eq!(fs::read_dir(&folder).unwrap().count(), 1);
        fs::remove_file(folder.join(OPTIONS)).unwrap();
        fs::remove_dir(&folder).unwrap();
    }
}
