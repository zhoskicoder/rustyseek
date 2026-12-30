//! Runs `rsk` as a person would, on a small made-up index of drive C: in a folder of its own.
//! Nothing on the real drive is listed.

use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::Write;
use std::os::windows::ffi::OsStringExt;
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};

use rustyseek_core::index::Key;
use rustyseek_core::{Builder, NewEntry, Skip, Source, VolumeMeta, flag, store};
use rustyseek_win::{Details, Volume, is_elevated};

const NOW: u32 = 1_798_000_000;
const ROOT: Key = Key { number: 5, sequence: 5 };

/// Takes the place of the folders in which Windows keeps the data of programs.
struct Home(PathBuf);

impl Drop for Home {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn drive_c() -> (Volume, Details) {
    let volumes = rustyseek_win::volumes().unwrap();
    let c = volumes.into_iter().find(|volume| volume.mounts.iter().any(|mount| mount == r"C:\")).unwrap();
    let details = c.details.clone().unwrap();
    (c, details)
}

impl Home {
    fn empty(name: &str) -> Self {
        let folder = std::env::temp_dir().join(format!("rustyseek-cli-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&folder);
        fs::create_dir_all(&folder).unwrap();
        Self(folder)
    }

    fn data(&self) -> PathBuf {
        self.0.join("RustySeek")
    }

    /// An index of drive C: with these files: path, size and age in days. Folders have a backslash at
    /// the end and come before what is in them.
    fn with(name: &str, files: &[(&str, u64, u32)]) -> Self {
        Self::of_medium(name, "", drive_c().1.serial, files)
    }

    fn of_medium(name: &str, label: &str, serial: u32, files: &[(&str, u64, u32)]) -> Self {
        let home = Self::empty(name);
        match is_elevated() {
            // An index in a folder that others can change is refused.
            true => rustyseek_win::create_private_dir(&home.data()).unwrap(),
            false => fs::create_dir(home.data()).unwrap(),
        }
        let mut builder = Builder::new(ROOT);
        let mut folders = vec![(String::new(), ROOT)];
        for (i, (path, size, days)) in files.iter().enumerate() {
            let key = Key { number: 100 + i as u32, sequence: 1 };
            let modified = NOW - days * 86_400;
            let (above, name) = path.trim_end_matches('\\').rsplit_once('\\').unwrap_or(("", path.trim_end_matches('\\')));
            let parent = folders.iter().find(|(folder, _)| folder == above).unwrap().1;
            let flags = if path.ends_with('\\') { flag::DIR } else { 0 };
            builder.push(NewEntry { name: name.as_bytes(), parent, key, size: *size, modified, flags, security: 0 }).unwrap();
            if flags == flag::DIR {
                folders.push((path.trim_end_matches('\\').into(), key));
            }
        }
        let id = drive_c().0.id;
        let meta = VolumeMeta { label: label.into(), serial, ..VolumeMeta::new(id.clone(), r"C:\", "NTFS", Source::Folders, NOW.into()) };
        let index = builder.finish(meta, Skip::default()).0;
        store::save(&index, &rustyseek_indexer::file_for(&home.data(), &id)).unwrap();
        home
    }

    /// The only index file.
    fn saved(&self) -> PathBuf {
        fs::read_dir(self.data()).unwrap().next().unwrap().unwrap().path()
    }

    fn command(&self) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_rsk"));
        // The first is used by administrators, the second by everybody else.
        let (ours, others) = if is_elevated() { ("ProgramData", "LOCALAPPDATA") } else { ("LOCALAPPDATA", "ProgramData") };
        command.env(ours, &self.0).env(others, self.0.join("others"));
        command
    }

    fn rsk<S: AsRef<OsStr>>(&self, arguments: impl IntoIterator<Item = S>) -> Output {
        self.command().args(arguments).stdin(Stdio::null()).output().unwrap()
    }

    fn rsk_with_input(&self, arguments: &[&str], input: &[u8]) -> Output {
        let mut program = self.command();
        let mut running = program.args(arguments).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
        // If it has ended already, the output will tell why.
        let _ = running.stdin.take().unwrap().write_all(input);
        running.wait_with_output().unwrap()
    }
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).replace("\r\n", "\n")
}

/// What was printed, and after that what went wrong.
fn all(output: &Output) -> String {
    text(&output.stdout) + &text(&output.stderr)
}

/// Paths of the results without the drive, and the heading above the similar ones where it stands.
fn rows(output: &Output) -> Vec<String> {
    let row = |line: &str| line.rsplit_once(r"C:\").map(|(_, name)| name.to_string()).or((line == "Similar names:").then(|| line.into()));
    text(&output.stdout).lines().filter_map(row).collect()
}

/// Shows that the index made here is really used.
#[test]
fn searching_and_browsing() {
    let home = Home::with("control", &[("annual report.txt", 1, 1), ("report annual.txt", 1, 1), ("last.pdf", 1, 1)]);
    let output = home.rsk(["search", "report", "annual", "disk:C", "--exact"]);
    assert!(output.status.success());
    assert_eq!(rows(&output).len(), 2);
    assert_eq!(rows(&home.rsk(["list", "--sort", "name"])), ["annual report.txt", "last.pdf", "report annual.txt"]);
    assert_eq!(rows(&home.rsk(["search", "*.txt", "!annual*"])), ["report annual.txt"]);
    let output = home.rsk_with_input(&["shell", "--exact"], b"\"annual report\"\nlast disk:C\n\n");
    assert_eq!(rows(&output), ["annual report.txt", "last.pdf"]);
}

#[test]
fn the_heading_above_similar_names_is_in_the_right_place() {
    let files = [("report a.txt", 10, 1), ("reprot b.txt", 40, 2), ("report c.txt", 30, 3), ("reprot d.txt", 20, 4)];
    let home = Home::with("heading", &files);
    let mut wrong = Vec::new();
    for order in [&["--sort", "relevance"][..], &["--sort", "size"], &["--sort", "date"], &["--sort", "name"], &["--reverse"]] {
        let shown = rows(&home.rsk(["search", "report"].iter().chain(order)));
        let heading = shown.iter().position(|row| row == "Similar names:").expect("there are two of each");
        let (above, below) = (&shown[..heading], &shown[heading + 1..]);
        if !above.iter().all(|name| name.contains("report")) || !below.iter().all(|name| name.contains("reprot")) {
            wrong.push(format!("{order:?}: {shown:?}"));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// Shells take the quotation marks away.
#[test]
fn an_argument_in_quotes_is_exact_text() {
    let home = Home::with("quotes", &[("annual report.pdf", 7, 1), ("report, annual.pdf", 7, 1), ("annual accounts.pdf", 7, 1)]);
    let found = |arguments: &[&str]| rows(&home.rsk(["search", "--exact"].iter().chain(arguments)));
    assert_eq!(found(&["annual", "report"]), ["annual report.pdf", "report, annual.pdf"]);
    assert_eq!(found(&["annual report"]), ["annual report.pdf"]);
    assert_eq!(found(&["\"annual report\""]), ["annual report.pdf"]);
    assert_eq!(found(&["annual", "!annual report"]), ["annual accounts.pdf", "report, annual.pdf"]);
    assert_eq!(found(&["annual r*.pdf"]), ["annual report.pdf"]);
    // Somebody may put everything in quotes because of the < in it.
    assert_eq!(found(&["annual report size:<1kb"]), ["annual report.pdf", "report, annual.pdf"]);
    assert_eq!(found(&["size:>1kb annual"]).len(), 0);
}

/// As copied in Explorer.
#[test]
fn a_path_with_a_space() {
    let home = Home::with("path", &[(r"Program Files\", 0, 1), (r"Program Files\Git\", 0, 1), (r"Program Files\Git\git.exe", 1, 1)]);
    assert_eq!(rows(&home.rsk(["search", r"C:\Program Files\Git\git.exe", "--exact"])), [r"Program Files\Git\git.exe"]);
}

#[test]
fn a_drive_that_is_not_there_is_not_passed_over_in_silence() {
    let home = Home::with("missing", &[("a", 1, 1)]);
    for command in ["verify", "unreadable", "index"] {
        let output = home.rsk([command, r"C:\rustyseek\no such drive"]);
        assert!(!output.status.success() && all(&output).contains(r"C:\rustyseek\no such drive\"), "{command}: {}", all(&output));
    }
}

/// Windows gives the slot of a card reader one volume id for all cards, and a network drive has only
/// its letter.
#[test]
fn the_files_of_another_medium_are_not_shown() {
    let serial = drive_c().1.serial;
    assert_ne!(serial, 0);
    let home = Home::of_medium("medium", "CARD A", serial ^ 1, &[("holiday.jpg", 1, 1)]);
    let output = home.rsk(["search", "holiday", "--exact"]);
    assert!(rows(&output).is_empty() && all(&output).contains("another medium"), "{}", all(&output));
}

/// As after renaming the drive in Explorer.
#[test]
fn a_drive_is_found_by_its_present_label() {
    let details = drive_c().1;
    let home = Home::of_medium("renamed", "An older label", details.serial, &[("a.txt", 1, 1)]);
    let wanted = |label: &str| rows(&home.rsk(["search", "a.txt", &format!("disk:{label}"), "--exact"])).len();
    assert_eq!(wanted("An older label"), 0);
    // A drive without a label cannot show the rest.
    assert!(details.label.is_empty() || wanted(&details.label) == 1, "{}", details.label);
}

#[test]
fn a_copied_index_does_not_show_everything_twice() {
    let home = Home::with("copied", &[("a.txt", 1, 1)]);
    fs::copy(home.saved(), home.data().join("older.rsk")).unwrap();
    assert_eq!(rows(&home.rsk(["search", "a.txt", "--exact"])), ["a.txt"]);
}

/// As when the disk is full.
#[test]
fn a_list_that_cannot_be_written_is_a_failure() {
    let home = Home::with("full", &[("a.txt", 1, 1)]);
    let file = home.0.join("all.txt");
    fs::write(&file, b"").unwrap();
    // Open for reading only, so that every write fails.
    let output = home.command().arg("list").stdin(Stdio::null()).stdout(fs::File::open(&file).unwrap()).output().unwrap();
    assert_eq!(fs::metadata(&file).unwrap().len(), 0);
    assert!(!output.status.success(), "{}", all(&output));
}

/// As in `rsk list | more` if somebody has seen enough.
#[test]
fn a_reader_that_stops_early_is_no_failure() {
    let home = Home::with("pipe", &[("a.txt", 1, 1)]);
    let mut running = home.command().arg("list").stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
    drop(running.stdout.take());
    let output = running.wait_with_output().unwrap();
    assert!(output.status.success(), "{}", all(&output));
}

#[test]
fn nothing_is_left_after_clearing() {
    let home = Home::with("clear", &[("a", 1, 1)]);
    // What remains if the program is ended while it saves.
    fs::write(home.data().join("other.tmp"), b"half").unwrap();
    let output = home.rsk(["clear"]);
    assert!(output.status.success() && all(&output).contains("1 drive."), "{}", all(&output));
    assert_eq!(fs::read_dir(&home.0).unwrap().count(), 0);
    let output = home.rsk(["clear"]);
    assert!(output.status.success() && all(&output).contains("no saved index."), "{}", all(&output));
}

#[test]
fn clearing_mentions_an_index_that_was_made_with_other_rights() {
    let home = Home::empty("others");
    let others = home.0.join("others").join("RustySeek");
    fs::create_dir_all(&others).unwrap();
    fs::write(others.join("d5c5cc70.rsk"), b"every name on this PC").unwrap();
    let output = home.rsk(["clear"]);
    assert!(all(&output).contains(others.to_str().unwrap()), "{}", all(&output));
    assert_eq!(fs::read_dir(&others).unwrap().count(), 1);
}

/// Every user may create this folder, or a link in its place, before an administrator does.
#[test]
fn an_administrator_does_not_trust_a_folder_of_somebody_else() {
    if !is_elevated() {
        return;
    }
    let home = Home::empty("planted");
    fs::create_dir(home.data()).unwrap();
    fs::write(home.data().join("important.tmp"), b"not ours").unwrap();
    for command in ["search", "clear"] {
        let output = home.rsk([command, "a"].iter().take(if command == "clear" { 1 } else { 2 }));
        assert!(!output.status.success() && all(&output).contains("not protected"), "{}", all(&output));
    }
    assert!(home.data().join("important.tmp").exists());
}

/// Windows does not allow such names, but Linux does, and NTFS keeps them.
#[test]
fn a_name_with_a_line_break_does_not_look_like_two_results() {
    let home = Home::with("break", &[("holiday.jpg\n2026-12-22 22:26      1 bytes  made up.exe\u{1b}[2J", 1, 1)]);
    let shown = text(&home.rsk(["search", "holiday", "--exact"]).stdout);
    // The result, the number of results, and how long loading took.
    assert_eq!(shown.lines().count(), 3, "{shown}");
    assert!(!shown.contains('\u{1b}'));
}

#[test]
fn what_is_typed_need_not_be_text() {
    let home = Home::with("typed", &[("a", 1, 1), ("found it.txt", 1, 1)]);
    let output = home.rsk_with_input(&["shell"], b"\xFF\xFE\n\0\na\0b\nfound\n\n");
    assert!(output.status.success() && all(&output).contains(r":\found it.txt"), "{}", all(&output));
    let output = home.rsk_with_input(&["watch", r"C:\rustyseek\no such drive"], b"\xFF\xFE\n\nexit\n");
    assert!(output.status.success(), "{}", all(&output));
    // Half of a character that takes two units.
    let output = home.rsk([OsString::from("search"), OsString::from_wide(&[0x61, 0xD800])]);
    assert!(!all(&output).contains("panicked"), "{}", all(&output));
}

#[test]
fn benchmarks() {
    let home = Home::empty("bench");
    let words = home.0.join("words.txt");
    fs::write(&words, "ext:pdf,docx\n\"a\"\n").unwrap();
    let table = text(&home.rsk([OsStr::new("bench"), "--files".as_ref(), "1000".as_ref(), "--words".as_ref(), words.as_os_str()]).stdout);
    let starts: Vec<&str> = table.lines().map(|line| &line[..line.len().min(15)]).collect();
    assert!(starts[1].starts_with("\"ext:pdf,docx\",") && starts[2].starts_with("\"\"\"a\"\"\","), "{table}");
    for kind in [&["bench"][..], &["bench", "edits"], &["bench", "mft"]] {
        let output = home.rsk(kind.iter().chain(&["--files", "0"]));
        assert!(!output.status.success() && all(&output).starts_with("rsk: --files"), "{kind:?}: {}", all(&output));
    }
}
