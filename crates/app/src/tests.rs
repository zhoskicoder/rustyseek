//! The whole window against a small PC that does not exist: real keys and clicks in a window nobody
//! sees, and the real answers of the service without its pipe.

use std::collections::{HashMap, VecDeque};
use std::ffi::OsStr;
use std::io::{self, ErrorKind, Read, Write};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::SeqCst};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rustyseek_core::index::Key as Number;
use rustyseek_core::{Builder, Catalog, DirId, NewEntry, Skip, Source as Way, Unreadable, VolumeIndex, VolumeMeta, flag, synth};
use rustyseek_gui::{App as Program, Contrast, Event, Hotkey, Keys, Picture, Rect, Ui, Verb, force_contrast};
use rustyseek_service::talk::{Source, Talk};
use rustyseek_service::viewer::{Files, Permits};
use rustyseek_wire::{Drive, LONGEST_REQUEST, Order, Reply, Request, State, receive};

use crate::app::{App, Command, Page, Setup, now};
use crate::link::Stream;
use crate::store::{Options, Target, Theme};
use crate::view::{self, Spot};
use crate::workers::Shell;

/// Everything may be seen.
struct Open;

impl Permits for Open {
    fn by_id(&self, _: &str, ids: &HashMap<u32, Vec<u32>>) -> HashMap<u32, Option<bool>> {
        ids.keys().map(|id| (*id, Some(true))).collect()
    }
    fn by_record(&self, _: &str, folders: &[(DirId, u32)]) -> HashMap<DirId, Option<bool>> {
        folders.iter().map(|(dir, _)| (*dir, Some(true))).collect()
    }

    fn by_path(&self, folders: &[(DirId, Vec<u8>)]) -> HashMap<DirId, Option<bool>> {
        folders.iter().map(|(dir, _)| (*dir, Some(true))).collect()
    }
}

/// After this time, something will never happen. Many tests at once can keep a PC busy for a while.
const PATIENCE: Duration = Duration::from_secs(60);

/// A PC with its service.
#[derive(Default)]
struct Pc {
    drives: Mutex<Vec<(VolumeIndex, State)>>,
    changes: AtomicU64,
    /// The service is running.
    is_up: AtomicBool,
    /// How long it thinks about an answer.
    delay: AtomicU64,
    /// It does not answer until a test lets it go on, however slow the PC is at the moment.
    is_held: AtomicBool,
    asked: Mutex<Vec<Request>>,
    apps: Mutex<Vec<Program>>,
    /// What was opened and how.
    opened: Mutex<Vec<String>>,
    /// Opening does not work.
    is_broken: AtomicBool,
    time_to_open: AtomicU64,
    /// What the service has to say about every search.
    note: Mutex<Option<String>>,
}

impl Files for Pc {
    fn with(&self, action: &mut dyn FnMut(&Catalog<&VolumeIndex>)) {
        let drives = self.drives.lock().unwrap();
        action(&Catalog { volumes: drives.iter().filter(|(_, state)| *state != State::Starting).map(|(index, _)| index).collect() });
    }
}

impl Source for Pc {
    fn drives(&self) -> Vec<Drive> {
        let drive = |(index, state): &(VolumeIndex, State)| Drive {
            mount: index.meta.mount.clone(),
            label: index.meta.label.clone(),
            file_system: index.meta.file_system.clone(),
            state: state.clone(),
            entries: 0,
            unreadable: index.meta.unreadable.len() as u32,
        };
        self.drives.lock().unwrap().iter().map(drive).collect()
    }
    fn changes(&self) -> u64 {
        self.changes.load(SeqCst)
    }
}

/// One connection.
struct Pipe {
    pc: Arc<Pc>,
    talk: Talk<Open>,
    answers: VecDeque<u8>,
}

impl Write for Pipe {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let mut rest = bytes;
        let message = receive(|buffer| rest.read(buffer), LONGEST_REQUEST)?.expect("whole messages are written at once");
        let request = Request::decode(&message).expect("the window asks correctly");
        std::thread::sleep(Duration::from_millis(self.pc.delay.load(SeqCst)));
        let end = Instant::now() + PATIENCE;
        while self.pc.is_held.load(SeqCst) && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(1));
        }
        if !self.pc.is_up.load(SeqCst) {
            return Err(ErrorKind::BrokenPipe.into());
        }
        self.pc.asked.lock().unwrap().push(request.clone());
        let mut reply = self.talk.answer(request, &*self.pc);
        if let Reply::Found(found) | Reply::Listed { found, .. } = &mut reply {
            found.notes.extend(self.pc.note.lock().unwrap().clone());
        }
        self.answers.extend(reply.encode());
        Ok(bytes.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Read for Pipe {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        self.answers.read(buffer)
    }
}

/// The shell of the PC.
struct Desk(Arc<Pc>);

impl Shell for Desk {
    fn apps(&self) -> io::Result<Vec<Program>> {
        Ok(self.0.apps.lock().unwrap().clone())
    }
    fn open(&self, what: &OsStr, verb: Verb) -> io::Result<()> {
        std::thread::sleep(Duration::from_millis(self.0.time_to_open.load(SeqCst)));
        if self.0.is_broken.load(SeqCst) {
            return Err(io::Error::other("this file is damaged"));
        }
        self.0.opened.lock().unwrap().push(format!("{verb:?} {}", what.display()));
        Ok(())
    }
    fn reveal(&self, path: &OsStr) -> io::Result<()> {
        self.0.opened.lock().unwrap().push(format!("Reveal {}", path.display()));
        Ok(())
    }
    fn exists(&self, path: &OsStr) -> bool {
        !path.to_string_lossy().contains("deleted")
    }
}

const HOUR: i64 = 3600;
const DAY: i64 = 24 * HOUR;

/// Makes a drive from `path|size|hours ago`. Folders end with a backslash, hidden things begin with a tilde.
fn drive(mount: &str, label: &str, more: usize, files: &[&str]) -> VolumeIndex {
    let root = Number { number: 5, sequence: 1 };
    let mut builder = Builder::new(root);
    let mut folders = HashMap::from([(String::new(), root)]);
    let mut next = 100;
    let mut add = |path: &str, size: u64, modified: i64| {
        let mut parent = String::new();
        for part in path.split_inclusive('\\') {
            let is_folder = part.ends_with('\\');
            let own = part.trim_end_matches('\\');
            let whole = format!("{parent}{part}");
            if is_folder && folders.contains_key(&whole) {
                parent = whole;
                continue;
            }
            next += 1;
            let key = Number { number: next, sequence: 1 };
            let flags = if is_folder { flag::DIR } else { 0 } | if own.starts_with('~') { flag::HIDDEN } else { 0 };
            let size = if is_folder { 0 } else { size };
            let name = own.trim_start_matches('~');
            let new =
                NewEntry { name: name.as_bytes(), parent: folders[&parent], key, size, modified: modified as u32, flags, security: 0 };
            builder.push(new).unwrap();
            if is_folder {
                folders.insert(whole.clone(), key);
                parent = whole;
            }
        }
    };
    for line in files {
        let [path, size, hours] = line.split('|').collect::<Vec<_>>()[..] else { panic!("{line}") };
        add(path, size.parse().unwrap(), now() - hours.parse::<i64>().unwrap() * HOUR);
    }
    let mut random = synth::Random::new(7);
    for i in 0..more {
        let folder = ["Photos", "Projects", "Music", "Archive", "Downloads"][i % 5];
        let name = format!("{folder}\\{}\\{}", synth::folder_name(&mut random), synth::file_name(&mut random));
        add(&name, random.number() >> (34 + random.below(28)), now() - (random.below(900) as i64) * DAY - (i as i64 % DAY));
    }
    let meta = VolumeMeta { label: label.into(), ..VolumeMeta::new(mount, mount, "NTFS", Way::Mft, now()) };
    builder.finish(meta, Skip::default()).0
}

fn pc() -> Arc<Pc> {
    let system = [
        r"Users\Sam\Documents\Reports\Annual report 2026.docx|348160|2",
        r"Users\Sam\Documents\Reports\Annual report 2025.docx|291840|8760",
        r"Users\Sam\Documents\Reports\Quarterly report Q3.xlsx|88064|1500",
        r"Users\Sam\Documents\Reports\Report template.dotx|40960|3100",
        r"Users\Sam\Documents\Invoices\Invoice 2026-041 Lindgren.pdf|131072|30",
        r"Users\Sam\Documents\Invoices\Invoice 2026-040 Okafor.pdf|126976|200",
        r"Users\Sam\Documents\Letters\Söderström Größe.txt|2048|400",
        r"Users\Sam\Documents\Отчёт за март.docx|51200|700",
        r"Users\Sam\Pictures\Iceland\IMG_4127.jpg|4718592|900",
        r"Users\Sam\Pictures\Iceland\Waterfall at dusk.jpg|6291456|901",
        r"Users\Sam\Pictures\Screenshots\Screenshot 2026-12-14.png|512000|360",
        r"Users\Sam\Desktop\Packing list.txt|1024|50",
        r"Users\Sam\Music\Field recordings\Rain on the roof.flac|38797312|5000",
        r"Users\Sam\Videos\Birthday 2026.mp4|734003200|1200",
        r"Users\Sam\~AppData\Local\Temp\report cache.tmp|77|1",
        r"~pagefile.sys|4294967296|1",
        r"Program Files\Inkwell\Inkwell.exe|9437184|4000",
        r"Program Files\Inkwell\report.dll|262144|4000",
        r"Windows\System32\drivers\etc\hosts|824|20000",
        r"Windows\System32\perfmon report.dll|155648|20000",
    ];
    let data = [
        r"Backup\Reports\Annual report 2024.docx|281600|17000",
        r"Backup\Reports\Annual report 2023.docx|270336|26000",
        r"Projects\Birdhouse\Plan.pdf|1048576|800",
        r"Projects\Birdhouse\Report on nesting.pdf|2097152|820",
        r"Films\Holiday.mkv|5368709120|9000",
    ];
    let mut disk = drive(r"C:\", "Windows", 0, &system);
    disk.meta.unreadable = vec![
        Unreadable { path: r"C:\Users\Sam\Documents\Damaged".into(), reason: "the drive cannot read this place".into(), record: None },
        Unreadable { path: r"C:\Users\Sam\Old".into(), reason: "the folder is damaged".into(), record: None },
    ];
    let app = |name: &str, id: &str| Program { name: name.into(), id: id.into(), folder: None };
    let apps = vec![
        app("Calculator", "Microsoft.WindowsCalculator_8wekyb3d8bbwe!App"),
        app("Paint", "Microsoft.Paint_8wekyb3d8bbwe!App"),
        app("Notepad", "Microsoft.WindowsNotepad_8wekyb3d8bbwe!App"),
        app("Report Studio", "ReportStudio"),
    ];
    Arc::new(Pc {
        drives: Mutex::new(vec![(disk, State::Current), (drive(r"D:\", "Data", 6_000, &data), State::Current)]),
        is_up: AtomicBool::new(true),
        apps: Mutex::new(apps),
        ..Pc::default()
    })
}

const NONE: Keys = Keys { control: false, shift: false, alt: false };
const CONTROL: Keys = Keys { control: true, ..NONE };
const ALT: Keys = Keys { alt: true, ..NONE };

const UP: u8 = 0x26;
const DOWN: u8 = 0x28;
const ENTER: u8 = 0x0D;
const ESCAPE: u8 = 0x1B;
const TAB: u8 = 0x09;

struct Test {
    ui: Rc<Ui>,
    app: App,
    pc: Arc<Pc>,
}

impl Test {
    fn new() -> Self {
        Self::with(pc(), None, 1.0)
    }

    fn with(pc: Arc<Pc>, folder: Option<PathBuf>, scale: f32) -> Self {
        let ui = Ui::for_tests(scale);
        let own = pc.clone();
        let connect = move || -> io::Result<Box<dyn Stream>> {
            if !own.is_up.load(SeqCst) {
                return Err(ErrorKind::NotFound.into());
            }
            Ok(Box::new(Pipe { pc: own.clone(), talk: Talk::new(Open), answers: VecDeque::new() }))
        };
        let setup = Setup { folder, connect: Box::new(connect), shell: Arc::new(Desk(pc.clone())), is_hidden: false, measure: None };
        let app = App::start(&ui, setup).unwrap();
        let mut test = Self { ui, app, pc };
        test.settle();
        test
    }

    /// Handles everything that happens, until nothing does any more.
    fn settle(&mut self) {
        let end = Instant::now() + PATIENCE;
        loop {
            match self.ui.next_event(Duration::from_millis(12)) {
                Some(event) => self.handle(event),
                // What is opened in another thread has been opened, too.
                None if self.app.is_answered() && self.app.icons.is_idle() && self.is_loaded() && self.app.users_of_shell() == 3 => break,
                None => assert!(Instant::now() < end, "it waits forever: {}", self.app.what_is_missing()),
            }
        }
    }

    /// Whether every line on the screen is there.
    fn is_loaded(&self) -> bool {
        let app = &self.app;
        let mut lines = app.top..(app.top + app.lines()).min(app.table.total);
        app.page != Page::Table || lines.all(|at| app.table.pages.contains_key(&(at / crate::app::PAGE)))
    }

    fn handle(&mut self, event: Event) {
        self.app.handle(&self.ui, event);
        self.check();
    }

    /// Handles only what has happened already.
    fn catch_up(&mut self) {
        while let Some(event) = self.ui.next_event(Duration::ZERO) {
            self.handle(event);
        }
    }

    /// Handles everything until something has come true.
    fn wait_until(&mut self, what: &str, is_true: impl Fn(&Self) -> bool) {
        // It may be true already, but not yet with what was pressed last.
        self.catch_up();
        let end = Instant::now() + PATIENCE;
        while !is_true(self) {
            assert!(Instant::now() < end, "{what}");
            if let Some(event) = self.ui.next_event(Duration::from_millis(12)) {
                self.handle(event);
            }
        }
    }

    /// What has to be true at any time.
    fn check(&self) {
        let app = &self.app;
        if !self.ui.is_visible() {
            return;
        }
        // While the table is made again, for example after the window was hidden for a moment, its place is kept.
        let is_waiting = app.page == Page::Table && !app.is_answered();
        assert!(app.selected < app.count().max(1) || is_waiting, "{} of {} on {:?}", app.selected, app.count(), app.page);
        assert!(app.top + app.lines() <= app.count().max(app.lines()) || is_waiting, "{} of {} on {:?}", app.top, app.count(), app.page);
        for (place, spot) in &app.spots {
            let is_inside = place.x >= 0.0 && place.y >= 0.0 && place.right() <= view::WIDTH && place.bottom() <= view::HEIGHT;
            assert!(is_inside && place.width > 5.0 && place.height > 5.0, "{spot:?} is at {place:?}");
        }
    }

    fn type_text(&mut self, text: &str) {
        for letter in text.chars() {
            self.ui.type_character(letter);
            while let Some(event) = self.ui.next_event(Duration::ZERO) {
                self.handle(event);
            }
        }
        self.settle();
    }

    fn write(&mut self, text: &str) {
        self.ui.set_text("");
        self.type_text(text);
    }

    fn press(&mut self, code: u8, keys: Keys) {
        self.ui.send_key(code, keys);
        self.settle();
    }

    fn letter(&mut self, letter: char) {
        self.press(letter as u8, CONTROL);
    }

    fn center(&self, wanted: &Spot) -> (f32, f32) {
        let (place, _) = self.app.spots.iter().find(|(_, spot)| spot == wanted).unwrap_or_else(|| panic!("no {wanted:?} on the screen"));
        (place.x + place.width / 2.0, place.y + place.height / 2.0)
    }

    fn hover(&mut self, spot: &Spot) {
        let (x, y) = self.center(spot);
        self.ui.send_move(x, y);
        self.settle();
    }

    fn click(&mut self, spot: &Spot) {
        let (x, y) = self.center(spot);
        self.ui.send_move(x, y);
        self.ui.send_click(x, y);
        self.settle();
    }

    fn click_on(&mut self, command: Command) {
        self.click(&Spot::Do(command));
    }

    fn names(&self) -> Vec<String> {
        self.app.rows.iter().map(|row| row.name.clone()).collect()
    }

    fn opened(&self) -> Vec<String> {
        std::mem::take(&mut *self.pc.opened.lock().unwrap())
    }

    /// What a screen reader was told last.
    fn said(&self) -> String {
        self.ui.recorded().said.clone().unwrap_or_default()
    }

    fn message(&self) -> String {
        self.app.message().map_or(String::new(), |message| message.text.clone())
    }

    /// Saves what the user would see if `RUSTYSEEK_PICTURES` names a folder.
    fn picture(&mut self, name: &str) {
        self.handle(Event::Paint);
        let picture = self.ui.picture().expect("it was drawn");
        let first = &picture.pixels[..4];
        assert!(picture.pixels.chunks(4).any(|pixel| pixel != first), "{name} is empty");
        let Some(folder) = std::env::var_os("RUSTYSEEK_PICTURES") else { return };
        let mut file = b"BM".to_vec();
        let numbers = [54 + picture.pixels.len() as u32, 0, 54, 40, picture.width, picture.height.wrapping_neg(), 32 << 16 | 1];
        numbers.into_iter().chain([0; 6]).for_each(|number| file.extend(number.to_le_bytes()));
        file.extend(&picture.pixels);
        std::fs::write(PathBuf::from(folder).join(format!("{name}.bmp")), file).unwrap();
    }
}

fn temporary(name: &str) -> PathBuf {
    let folder = std::env::temp_dir().join(format!("rustyseek test {name} {}", std::process::id()));
    std::fs::create_dir_all(&folder).unwrap();
    folder
}

#[test]
fn typing_finds_and_enter_opens() {
    let mut test = Test::new();
    test.type_text("annual report");
    assert_eq!(test.names()[..2], ["Annual report 2026.docx", "Annual report 2025.docx"]);
    test.press(DOWN, NONE);
    test.press(ENTER, NONE);
    assert_eq!(test.opened(), [r"Open C:\Users\Sam\Documents\Reports\Annual report 2025.docx"]);
    assert!(!test.ui.is_visible());
    // The next search begins with an empty text and what was opened before.
    test.handle(Event::Hotkey);
    test.settle();
    assert_eq!((test.app.text.as_str(), test.names()), ("", vec!["Annual report 2025.docx".to_owned()]));
    test.press(ENTER, CONTROL);
    assert_eq!(test.opened(), [r"Reveal C:\Users\Sam\Documents\Reports\Annual report 2025.docx"]);
}

/// Looks at every page. With `RUSTYSEEK_PICTURES` the pictures are saved.
#[test]
fn every_page_can_be_drawn() {
    for (scale, themes) in [(1.0, &[Theme::Dark, Theme::Light][..]), (1.5, &[Theme::Dark]), (0.5, &[Theme::Dark])] {
        for theme in themes {
            let name = |page: &str| format!("{page} {theme:?} {scale}").to_lowercase();
            let mut test = Test::with(pc(), None, scale);
            test.app.run(&test.ui, Command::Theme(*theme));
            test.settle();
            test.picture(&name("1 welcome"));
            test.type_text("report");
            test.picture(&name("2 results"));
            test.hover(&Spot::Row(3));
            test.picture(&name("3 hover"));
            test.press(TAB, NONE);
            test.picture(&name("4 table"));
            test.click_on(Command::SortBy(Order::Size));
            test.picture(&name("5 table by size"));
            test.app.run(&test.ui, Command::Go(Page::Options));
            test.settle();
            test.picture(&name("6 options"));
            test.click_on(Command::Shortcut);
            test.picture(&name("7 recording"));
            test.press(ESCAPE, NONE);
            test.click_on(Command::Go(Page::Help));
            test.picture(&name("8 help"));
            test.click_on(Command::Go(Page::Drives));
            test.picture(&name("9 drives"));
            test.write("xqzw size:>1gb");
            test.picture(&name("a nothing"));
            test.write("size:abc");
            test.picture(&name("b wrong filter"));
            test.write("");
            for text in ["annual report 2026", "rain", "waterfall", "calculator"] {
                test.write(text);
                test.press(ENTER, NONE);
                test.handle(Event::Hotkey);
                test.settle();
            }
            test.picture(&name("c opened before"));
            test.pc.is_up.store(false, SeqCst);
            test.write("report");
            test.picture(&name("d no service"));
            test.pc.is_up.store(true, SeqCst);
            for (at, (_, state)) in test.pc.drives.lock().unwrap().iter_mut().enumerate() {
                *state = [State::Scanning(Some(42)), State::Starting][at].clone();
            }
            let mut test = Test::with(test.pc.clone(), None, scale);
            test.app.run(&test.ui, Command::Theme(*theme));
            test.settle();
            test.picture(&name("e first start"));
        }
    }
}

/// Some letters are joined, some run from right to left, and some are pictures.
#[test]
fn names_in_every_script_can_be_drawn() {
    let names = [
        "تقرير المبيعات 2026.docx|348160|2",
        "التقرير السنوي.pdf|348160|3",
        "דוח שנתי 2026.pdf|291840|30",
        "\u{200F}\u{200F}דוח שנתי 2026 - עותק.pdf|291840|31",
        "年度報告 2026.pdf|88064|1500",
        "年次報告書2026.xlsx|40960|3100",
        "연간 보고서 2026.hwp|131072|30",
        "รายงานประจำปี 2026.docx|126976|200",
        "वार्षिक रिपोर्ट 2026.docx|2048|400",
        "🎉 Party 🥳 2026 👩‍👩‍👧 family.mp4|51200|700",
        "Báo cáo thường niên 2026 với một cái tên rất dài mà không vừa với một dòng trong cửa sổ này chút nào cả.docx|1|1",
        "2026 ﷽ Zalgo Z̸̢͎͎͉̈́̈́a̴͚͌l̵͇̈́g̶̱̈́o̸͈͝.txt|4718592|900",
        "2026 \u{202E}fdp.exe|4718592|900",
        "2026\u{1}\u{7}\nsecond line.txt|1|1",
    ];
    let folders = [r"مشاريع\", r"דוחות\", r"文件\", ""];
    let files: Vec<String> = names.iter().enumerate().map(|(i, name)| format!("{}{name}", folders[i % folders.len()])).collect();
    let files: Vec<&str> = files.iter().map(String::as_str).collect();
    let pc = Arc::new(Pc {
        drives: Mutex::new(vec![(drive(r"C:\", "Windows", 0, &files), State::Current)]),
        is_up: AtomicBool::new(true),
        ..Pc::default()
    });
    let mut test = Test::with(pc, None, 1.0);
    // The parts that fit are marked, also in the middle of a word whose letters are joined.
    for (at, text) in ["2026", "قرير", "דוח", "報告", "보고", "рапорт", "รายงาน", "रिपो", "🥳"].into_iter().enumerate()
    {
        test.write(text);
        assert_eq!(test.names().is_empty(), text == "рапорт", "{text}");
        test.picture(&format!("s{at} script"));
    }
    test.write("2026");
    test.press(TAB, NONE);
    assert_eq!(test.app.count(), 13);
    test.picture("s table");
}

/// Prints a table instead of deciding anything, because it depends on the PC.
#[test]
#[ignore = "only measures"]
fn how_long_drawing_takes() {
    for scale in [1.0, 1.25, 1.5, 2.0, 2.5, 3.0] {
        let mut test = Test::with(pc(), None, scale);
        test.type_text("report");
        let mut times: Vec<Duration> = (0..60)
            .map(|_| {
                let started = Instant::now();
                test.app.handle(&test.ui, Event::Paint);
                started.elapsed()
            })
            .collect();
        times.sort();
        println!("scale {scale}: median {:?}, 95% {:?}, longest {:?}", times[30], times[57], times[59]);
    }
}

#[test]
fn an_early_enter_waits_for_the_results() {
    let mut test = Test::new();
    test.type_text("annual report 2025");
    // The results on the screen are still those for the letters before.
    test.pc.delay.store(150, SeqCst);
    test.ui.set_text("");
    "waterfall".chars().for_each(|letter| test.ui.type_character(letter));
    test.ui.send_key(ENTER, NONE);
    test.settle();
    assert_eq!(test.opened(), [r"Open C:\Users\Sam\Pictures\Iceland\Waterfall at dusk.jpg"]);
    // Whoever changes the text again does not want that any more.
    test.handle(Event::Hotkey);
    test.settle();
    test.pc.is_held.store(true, SeqCst);
    "rain".chars().for_each(|letter| test.ui.type_character(letter));
    test.ui.send_key(ENTER, NONE);
    test.catch_up();
    test.ui.type_character('x');
    test.catch_up();
    test.pc.is_held.store(false, SeqCst);
    test.settle();
    assert_eq!((test.opened(), test.ui.is_visible()), (vec![], true));
}

#[test]
fn a_click_opens_and_the_window_stays_a_moment() {
    let mut test = Test::new();
    test.type_text("annual report 2025");
    // The second click of a double click must hit nothing else.
    let (x, y) = test.center(&Spot::Row(0));
    test.ui.send_double_click(x, y);
    test.catch_up();
    assert!(test.ui.is_visible() && test.message().starts_with("Opening"));
    test.wait_until("it opens", |test| !test.pc.opened.lock().unwrap().is_empty());
    assert_eq!(test.opened(), [r"Open C:\Users\Sam\Documents\Reports\Annual report 2025.docx"]);
    std::thread::sleep(Duration::from_millis(600));
    test.settle();
    assert!(!test.ui.is_visible());
    // Pressing on one line and letting go on another one does nothing.
    test.handle(Event::Hotkey);
    test.settle();
    test.write("report");
    let ((x, y), (_, other)) = (test.center(&Spot::Row(2)), test.center(&Spot::Row(5)));
    test.ui.send_press(x, y);
    test.ui.send_release(x, other);
    test.settle();
    assert_eq!((test.opened(), test.app.selected), (vec![], 2));
}

#[test]
fn everything_about_a_result_works() {
    let mut test = Test::new();
    test.type_text("inkwell");
    test.click(&Spot::Row(0));
    assert_eq!(test.opened().len(), 1);
    test.handle(Event::Hotkey);
    test.settle();
    test.type_text("inkwell.exe");
    let path = r"C:\Program Files\Inkwell\Inkwell.exe";
    assert_eq!(test.names()[0], "Inkwell.exe");
    assert_eq!(test.said(), format!(r"Inkwell.exe, C:\Program Files\Inkwell, 1 of {}", test.app.count()));
    test.letter('C');
    assert_eq!((test.ui.recorded().clipboard.clone().unwrap(), test.message()), (path.to_owned(), "Path copied".into()));
    test.press(b'C', Keys { control: true, shift: true, alt: false });
    assert_eq!((test.ui.recorded().clipboard.clone().unwrap(), test.message().contains("Paste")), (format!("file {path}"), true));
    assert_eq!(test.said(), test.message());
    test.press(ENTER, ALT);
    test.handle(Event::Hotkey);
    test.settle();
    test.write("inkwell.exe");
    test.press(ENTER, Keys { control: true, shift: true, alt: false });
    assert_eq!(test.opened(), [format!("Properties {path}"), format!("AsAdmin {path}")]);
    // A document cannot do that.
    test.handle(Event::Hotkey);
    test.settle();
    test.write("packing list");
    test.press(ENTER, Keys { control: true, shift: true, alt: false });
    assert!(test.ui.is_visible() && test.opened().is_empty() && test.message().contains("Only programs"));
    // The buttons on the line.
    test.hover(&Spot::Row(0));
    test.click(&Spot::OnRow(0, Command::Copy));
    assert_eq!(test.ui.recorded().clipboard.take().unwrap(), r"C:\Users\Sam\Desktop\Packing list.txt");
    test.click(&Spot::OnRow(0, Command::Reveal));
    assert_eq!(test.opened(), [r"Reveal C:\Users\Sam\Desktop\Packing list.txt"]);
}

#[test]
fn a_menu_offers_what_fits() {
    let mut test = Test::new();
    test.type_text("packing");
    let (x, y) = test.center(&Spot::Row(0));
    // Show in folder is the second entry.
    test.ui.recorded().answers.push_back(2);
    test.ui.send_right_click(x, y);
    test.settle();
    assert_eq!(test.opened(), [r"Reveal C:\Users\Sam\Desktop\Packing list.txt"]);
    test.handle(Event::Hotkey);
    test.settle();
    test.type_text("calc");
    test.press(0x5D, NONE);
    let menus = format!("{:?}", test.ui.recorded().menus);
    assert!(menus.contains("Show in folder") && menus.contains("Copy name") && menus.contains("Run as administrator"), "{menus}");
    // An app has no folder and no path.
    let last = format!("{:?}", test.ui.recorded().menus.last().unwrap());
    assert!(!last.contains("folder") && !last.contains("path"), "{last}");
}

#[test]
fn filters_from_the_menu_can_be_seen_in_the_text() {
    let mut test = Test::new();
    test.type_text("report");
    let all = test.app.found.total;
    // The first entry of the menu: changed today.
    test.ui.recorded().answers.push_back(1);
    test.letter('F');
    assert_eq!(test.app.text, "report modified:today ");
    assert!(test.app.found.total < all);
    // The next one replaces it, and the menu shows what is chosen.
    test.ui.recorded().answers.push_back(2);
    test.click_on(Command::FilterMenu);
    assert_eq!(test.app.text, "report modified:yesterday ");
    let menu = format!("{:?}", test.ui.recorded().menus[1]);
    assert!(menu.contains(r#""Today", is_checked: true"#) && menu.contains(r#""Yesterday", is_checked: false"#), "{menu}");
    test.app.run(&test.ui, Command::Kind(3));
    test.app.run(&test.ui, Command::RemoveFilters);
    test.settle();
    assert_eq!((test.app.text.as_str(), test.app.kind, test.app.found.total), ("report", 0, all));
    // A filter without a value explains itself instead of showing every file.
    test.write("size:");
    assert_eq!((test.app.is_unfinished(), test.app.count()), (true, 0));
    test.press(ENTER, NONE);
    assert!(test.opened().is_empty() && test.ui.is_visible());
    test.write("report size:");
    assert_eq!((test.app.is_unfinished(), test.app.found.total), (false, all));
}

#[test]
fn kinds_show_only_what_they_say() {
    let mut test = Test::new();
    for (kind, name) in [(1, "Iceland"), (2, "Annual report 2026.docx"), (3, "Waterfall at dusk.jpg"), (4, "Birthday 2026.mp4")] {
        test.press(b'1' + kind, CONTROL);
        assert_eq!(test.app.kind, usize::from(kind));
        let text = name.split('.').next().unwrap();
        test.write(text);
        assert_eq!(test.names()[0], name);
        // Without any text there are the newest ones.
        test.write("");
        let dates: Vec<u32> = test.app.rows.iter().map(|row| row.modified).collect();
        assert!(dates.len() > 1 && dates.is_sorted_by(|a, b| a >= b), "{name}: {dates:?}");
    }
    test.press(b'1', CONTROL);
    assert!(test.app.is_blank() && test.app.rows.is_empty());
}

#[test]
fn a_long_list_can_be_sorted_and_scrolled() {
    let mut test = Test::new();
    test.press(TAB, NONE);
    let total = test.app.count();
    assert!(test.app.page == Page::Table && total > 6_000);
    for (order, expected) in [(Order::Size, "Holiday.mkv"), (Order::Date, "Report cache")] {
        test.click_on(Command::SortBy(order));
        let first = test.app.row(0).unwrap();
        if order == Order::Size {
            assert_eq!(first.name, expected);
        }
        test.click_on(Command::SortBy(order));
        assert!(test.app.table.reverse && test.app.row(0).unwrap() != first);
    }
    // Everything on the screen is loaded wherever the user goes.
    test.press(0x23, CONTROL);
    assert_eq!((test.app.selected, test.app.top), (total - 1, total - view::TABLE_ROWS));
    assert!(test.app.row(total - 1).is_some());
    let (x, y) = test.center(&Spot::Scrollbar);
    test.ui.send_press(x, y);
    test.ui.send_move(x, y - 60.0);
    test.ui.send_release(x, y - 60.0);
    test.settle();
    assert!(test.app.top > total / 4 && test.app.top < total / 2, "{}", test.app.top);
    test.press(0x24, CONTROL);
    assert_eq!((test.app.selected, test.app.top), (0, 0));
    // One click selects, two open.
    test.click(&Spot::Row(4));
    assert_eq!((test.app.selected, test.opened()), (4, vec![]));
    let (x, y) = test.center(&Spot::Row(4));
    test.ui.send_double_click(x, y);
    test.wait_until("it opens", |test| !test.pc.opened.lock().unwrap().is_empty());
    test.settle();
    assert_eq!(test.opened().len(), 1);
}

#[test]
fn hidden_files_can_be_left_out() {
    let folder = temporary("hidden");
    let mut test = Test::with(pc(), Some(folder.clone()), 1.0);
    test.type_text("report cache ext:tmp");
    let is_there = |test: &Test| test.names().contains(&"report cache.tmp".to_owned());
    assert!(is_there(&test));
    test.letter('H');
    assert!(!is_there(&test) && test.message().contains("left out"));
    drop(test);
    // The choice survives.
    let mut test = Test::with(pc(), Some(folder.clone()), 1.0);
    assert!(!test.app.options.show_hidden);
    test.letter('H');
    drop(test);
    std::fs::remove_dir_all(folder).unwrap();
}

#[test]
fn changes_on_the_drives_appear_by_themselves() {
    let mut test = Test::new();
    test.type_text("annual report");
    test.press(DOWN, NONE);
    let selected = test.app.row(1).unwrap();
    {
        let more = [r"Users\Sam\Documents\Annual report.docx|5000|0", r"Backup\Reports\Annual report 2024.docx|281600|17000"];
        let mut drives = test.pc.drives.lock().unwrap();
        drives[1].0 = drive(r"D:\", "Data", 10, &more);
    }
    test.pc.changes.fetch_add(1, SeqCst);
    test.wait_until("the new file is there", |test| test.names()[0] == "Annual report.docx");
    // The selection stays with the file, not with the line.
    assert_eq!(test.app.row(test.app.selected).unwrap().target, selected.target);
}

#[test]
fn the_table_stays_with_the_selected_file() {
    let mut test = Test::new();
    test.pc.drives.lock().unwrap()[1].0.track(rustyseek_core::Track::Records);
    test.press(TAB, NONE);
    test.app.run(&test.ui, Command::SortBy(Order::Date));
    test.settle();
    for _ in 0..60 {
        test.press(DOWN, NONE);
    }
    let line = |test: &Test| test.app.selected - test.app.top;
    let (selected, first) = (test.app.row(test.app.selected).unwrap().target, test.app.row(test.app.top).unwrap().target);
    let before = (test.app.selected, line(&test));
    let add = |test: &mut Test, count: u32, modified: i64| {
        let drives = &mut test.pc.drives.lock().unwrap();
        for i in 0..count {
            let facts = rustyseek_core::Facts { size: 1, modified: (now() - modified) as u32, ..Default::default() };
            drives[1]
                .0
                .edit()
                .insert(0, format!("new {modified} {i}.txt").as_bytes(), Some(1_000_000 + modified as u32 + i), facts)
                .unwrap();
        }
    };
    // New files at the beginning, and a very old one, which is behind it.
    add(&mut test, 25, 10);
    add(&mut test, 1, 900 * DAY);
    test.press(0x74, NONE);
    assert_eq!((test.app.selected, line(&test)), (before.0 + 25, before.1));
    assert_eq!(test.app.row(test.app.selected).unwrap().target, selected);
    assert_eq!(test.app.row(test.app.top).unwrap().target, first);
    // At the beginning, what is new can be seen.
    test.press(0x24, CONTROL);
    add(&mut test, 3, 5);
    test.press(0x74, NONE);
    assert_eq!((test.app.top, test.app.selected), (0, 3));
    assert!(test.app.row(0).unwrap().name.starts_with("new 5 "));
    // Enter means what can be seen, even if it is gone in the meantime. Then Windows explains that.
    let name = test.app.row(3).unwrap().name;
    let number: u32 = name.trim_start_matches("new 10 ").trim_end_matches(".txt").parse().unwrap();
    {
        let drives = &mut test.pc.drives.lock().unwrap();
        let mut editor = drives[1].0.edit();
        let entry = editor.find_record(1_000_010 + number).next().unwrap();
        editor.remove(entry);
    }
    test.pc.is_held.store(true, SeqCst);
    test.ui.send_key(0x74, NONE);
    test.ui.send_key(ENTER, NONE);
    test.catch_up();
    test.pc.is_held.store(false, SeqCst);
    test.settle();
    assert_eq!(test.opened(), [format!(r"Open D:\{name}")]);
}

/// Between the question and its answer the user goes on.
#[test]
fn nothing_is_lost_while_the_table_is_made_again() {
    let mut test = Test::new();
    test.press(TAB, NONE);
    for _ in 0..40 {
        test.press(0x22, NONE);
    }
    let at = test.app.selected;
    assert!(at > 500);
    let row = |test: &Test, at: u64| test.app.row(at).unwrap();
    let wanted = row(&test, at - 2);
    test.pc.delay.store(60, SeqCst);
    test.ui.send_key(0x74, NONE);
    test.ui.send_key(UP, NONE);
    test.catch_up();
    test.ui.send_key(UP, NONE);
    // Whatever arrives when, the screen never becomes empty.
    test.wait_until("it is answered", |test| {
        assert!(test.is_loaded());
        test.app.is_answered()
    });
    assert_eq!((test.app.selected, row(&test, test.app.selected)), (at - 2, wanted.clone()));
    test.handle(Event::Wheel(9.0));
    let top = test.app.top;
    test.ui.send_key(0x74, NONE);
    test.catch_up();
    test.handle(Event::Wheel(5.0));
    test.settle();
    assert_eq!(test.app.top, top + 5);
    // Enter opens what can be seen, and at once.
    let before = row(&test, at - 3).name;
    test.ui.send_key(0x74, NONE);
    test.ui.send_key(UP, NONE);
    test.ui.send_key(ENTER, NONE);
    test.catch_up();
    assert!(!test.ui.is_visible());
    test.wait_until("it opens", |test| !test.pc.opened.lock().unwrap().is_empty());
    assert!(test.opened()[0].ends_with(&before));
    // Only a line that is still on its way has to be waited for.
    test.handle(Event::Hotkey);
    test.press(TAB, NONE);
    let end = |test: &mut Test| {
        test.pc.is_held.store(true, SeqCst);
        test.ui.send_key(0x23, CONTROL);
        test.ui.send_key(ENTER, NONE);
        test.catch_up();
        assert!(test.ui.is_visible() && test.app.row(test.app.selected).is_none());
    };
    end(&mut test);
    // Whoever goes on does not want that any more.
    test.ui.send_key(UP, NONE);
    test.catch_up();
    test.pc.is_held.store(false, SeqCst);
    test.settle();
    assert!(test.ui.is_visible() && test.opened().is_empty());
    let last = row(&test, test.app.count() - 1).name;
    test.press(TAB, NONE);
    test.press(TAB, NONE);
    end(&mut test);
    test.pc.is_held.store(false, SeqCst);
    test.settle();
    assert!(test.opened()[0].ends_with(&last));
}

#[test]
fn a_list_that_comes_too_late_is_forgotten() {
    let mut test = Test::new();
    test.pc.delay.store(60, SeqCst);
    test.ui.send_key(TAB, NONE);
    test.catch_up();
    std::thread::sleep(Duration::from_millis(20));
    test.ui.send_key(ESCAPE, NONE);
    test.wait_until("the service may forget it", |test| test.pc.asked.lock().unwrap().last() == Some(&Request::Forget));
    // It is there again when the window is.
    test.handle(Event::Hotkey);
    test.settle();
    assert!(test.app.page == Page::Table && test.app.count() > 6_000 && test.app.row(0).is_some());
}

/// The first click changes what is on the screen, and the second one of a double click hits that.
#[test]
fn a_double_click_cannot_open_what_has_just_appeared() {
    let mut test = Test::new();
    let hits_a_row =
        |test: &Test, (x, y): (f32, f32)| test.app.spots.iter().any(|(at, spot)| matches!(spot, Spot::Row(_)) && at.contains(x, y));
    test.press(0x70, NONE);
    let at = test.center(&Spot::Do(Command::Type("size:>100mb")));
    test.ui.send_click(at.0, at.1);
    test.settle();
    assert!(test.app.page == Page::Search && hits_a_row(&test, at));
    test.ui.send_second_click(at.0, at.1);
    test.settle();
    assert_eq!((test.opened(), test.ui.is_visible(), test.app.selected), (vec![], true, 0));
    // The last line leads to the table.
    test.write("a");
    test.press(0x23, CONTROL);
    let at = test.center(&Spot::Row(test.app.selected));
    test.ui.send_click(at.0, at.1);
    test.settle();
    assert!(test.app.page == Page::Table && hits_a_row(&test, at));
    test.ui.send_second_click(at.0, at.1);
    test.settle();
    assert_eq!((test.opened(), test.ui.is_visible(), test.app.selected), (vec![], true, 0));
    // Some people double-click on everything.
    for (command, page) in [(Command::ToggleTable, Page::Search), (Command::Go(Page::Options), Page::Options)] {
        let (x, y) = test.center(&Spot::Do(command));
        test.ui.send_double_click(x, y);
        test.settle();
        assert_eq!(test.app.page, page);
    }
}

#[test]
fn copying_after_coming_back_means_the_result() {
    let mut test = Test::new();
    test.type_text("annual report");
    let paths = [r"C:\Users\Sam\Documents\Reports\Annual report 2026.docx", r"C:\Users\Sam\Documents\Reports\Annual report 2025.docx"];
    test.press(ESCAPE, NONE);
    test.handle(Event::Hotkey);
    test.settle();
    // The text is selected, but not by the user.
    test.letter('C');
    assert_eq!(test.ui.recorded().clipboard.take().as_deref(), Some(paths[0]));
    test.press(DOWN, NONE);
    test.letter('C');
    assert_eq!(test.ui.recorded().clipboard.take().as_deref(), Some(paths[1]));
}

#[test]
fn an_open_quotation_mark_does_not_swallow_filters() {
    let mut test = Test::new();
    test.press(b'3', CONTROL);
    test.type_text("\"annual rep");
    assert_eq!(test.names()[..2], ["Annual report 2026.docx", "Annual report 2025.docx"]);
    // Under 100 KB, from the menu.
    test.write("\"report");
    test.ui.recorded().answers.push_back(12);
    test.letter('F');
    assert_eq!(test.app.text, "\"report\" size:<100kb ");
    let sizes: Vec<u64> = test.app.rows.iter().filter_map(|row| row.size).collect();
    assert!(sizes.len() > 1 && sizes.iter().all(|size| *size < 102_400), "{sizes:?}");
}

#[test]
fn the_selection_stays_when_something_opened_before_is_gone() {
    let mut test = Test::new();
    test.type_text("packing list");
    test.press(ENTER, NONE);
    for _ in 0..3 {
        test.app.local.history.add(Target::File(br"C:\deleted.txt".to_vec()), "deleted.txt", false, now());
    }
    test.handle(Event::Hotkey);
    assert_eq!(test.names(), ["deleted.txt", "Packing list.txt"]);
    test.ui.send_key(DOWN, NONE);
    test.wait_until("somebody has looked", |test| test.names().len() == 1);
    assert_eq!(test.app.row(test.app.selected).unwrap().name, "Packing list.txt");
}

#[test]
fn a_hidden_window_does_nothing_with_keys() {
    let mut test = Test::new();
    test.type_text("packing list");
    test.press(ESCAPE, NONE);
    // The menu of the icon is closed without choosing anything.
    test.handle(Event::TrayClick(true));
    test.press(ENTER, NONE);
    test.press(TAB, NONE);
    assert_eq!((test.opened(), test.app.page), (vec![], Page::Search));
    test.handle(Event::Hotkey);
    test.settle();
    test.press(ENTER, NONE);
    assert_eq!(test.opened().len(), 1);
}

#[test]
fn the_icon_opens_and_closes_the_window() {
    let mut test = Test::new();
    test.type_text("packing list");
    // Before the icon gets the click, the window has lost the keyboard to it.
    test.handle(Event::Deactivated);
    test.handle(Event::TrayClick(false));
    assert!(!test.ui.is_visible());
    test.handle(Event::TrayClick(false));
    assert!(test.ui.is_visible() && test.app.text == "packing list");
    // Whoever clicks everything twice sees the window in any case.
    test.handle(Event::Deactivated);
    test.handle(Event::TrayClick(false));
    test.handle(Event::Show);
    assert!(test.ui.is_visible());
    // The click has nothing to do with something that was opened before.
    test.settle();
    test.press(ENTER, NONE);
    test.handle(Event::TrayClick(false));
    assert!(test.ui.is_visible() && test.app.text.is_empty());
}

#[test]
fn every_question_is_answered_without_the_service() {
    let mut test = Test::new();
    test.pc.is_up.store(false, SeqCst);
    test.type_text("report");
    test.write("");
    // The newest pictures.
    test.press(b'4', CONTROL);
    assert!(test.app.is_answered() && test.app.count() == 0);
    test.press(ENTER, NONE);
    test.press(TAB, NONE);
    assert!(test.app.is_answered() && test.app.count() == 0);
    assert!(test.said().starts_with("Files cannot be searched at the moment"), "{}", test.said());
    test.press(ENTER, NONE);
    test.press(TAB, NONE);
    test.pc.is_up.store(true, SeqCst);
    test.wait_until("the pictures are there", |test| test.names().len() > 5);
    test.settle();
    // Nobody waits for that any more.
    assert_eq!((test.opened(), test.ui.is_visible()), (vec![], true));
}

#[test]
fn a_slow_search_is_no_mistake_of_the_user() {
    let mut test = Test::new();
    *test.pc.note.lock().unwrap() = Some("the search took too long, so there may be more".into());
    test.press(TAB, NONE);
    assert!(test.app.count() > 6_000 && !test.app.is_unfinished());
    test.picture("f slow");
    test.write("xqzwk");
    assert_eq!(test.said(), "Nothing found. The search took too long, so there may be more");
}

#[test]
fn changes_are_shown_as_soon_as_the_mouse_rests() {
    let mut test = Test::new();
    test.type_text("annual report");
    let moved = Instant::now();
    test.hover(&Spot::Row(0));
    test.pc.drives.lock().unwrap()[1].0 = drive(r"D:\", "Data", 0, &[r"Annual report.docx|5000|0"]);
    test.pc.changes.fetch_add(1, SeqCst);
    test.handle(Event::Timer(1));
    test.settle();
    // On a very busy PC, all of this can take longer.
    if moved.elapsed() < crate::app::CALM {
        assert_ne!(test.names()[0], "Annual report.docx", "somebody may be about to click");
    }
    test.wait_until("the new file is there", |test| test.names()[0] == "Annual report.docx");
}

#[test]
fn forgetting_everything_takes_two_clicks() {
    let mut test = Test::new();
    for text in ["packing list", "rain on"] {
        test.write(text);
        test.press(ENTER, NONE);
        test.handle(Event::Hotkey);
        test.settle();
    }
    test.letter(188 as char);
    let line = |command: Command| view::choices(&test.app).iter().position(|choice| choice.command == command).unwrap() as u64;
    let (forget, quit) = (line(Command::ForgetAll), line(Command::Quit));
    // Next to the buttons nothing happens.
    test.click(&Spot::Row(forget));
    test.click(&Spot::Row(quit));
    assert!(!test.app.is_asked_to_forget() && !test.ui.recorded().has_quit);
    let (x, y) = test.center(&Spot::Do(Command::ForgetAll));
    test.ui.send_double_click(x, y);
    test.settle();
    assert!(test.message().starts_with("Do that again") && test.app.local.history.all.len() == 2);
    // Whoever does something else has changed their mind.
    test.press(UP, NONE);
    test.press(DOWN, NONE);
    test.click_on(Command::ForgetAll);
    assert_eq!(test.app.local.history.all.len(), 2);
    test.click_on(Command::ForgetAll);
    assert!(test.app.local.history.all.is_empty() && test.message() == "Everything has been forgotten");
    test.click_on(Command::Quit);
    assert!(test.ui.recorded().has_quit);
}

#[test]
fn the_scrollbar_can_be_held_anywhere() {
    let mut test = Test::new();
    test.press(TAB, NONE);
    test.handle(Event::Wheel(3_000.0));
    test.settle();
    let (before, (top, height)) = (test.app.top, view::thumb(&test.app).unwrap());
    let x = view::WIDTH - 7.0;
    for share in [0.1, 0.9] {
        test.ui.send_press(x, top + height * share);
        test.catch_up();
        assert_eq!(test.app.top, before);
        test.ui.send_move(x, top + height * share + 10.0);
        test.catch_up();
        let moved = view::thumb(&test.app).unwrap().0 - top;
        assert!((moved - 10.0).abs() < 0.2, "{moved}");
        test.ui.send_move(x, top + height * share);
        test.ui.send_release(x, top + height * share);
        test.settle();
        assert_eq!(test.app.top, before);
    }
}

/// Whether something in the middle of a part of the picture stands out against its background. The round corners
/// belong to what is behind it.
fn is_visible(picture: &Picture, place: Rect) -> bool {
    let place = Rect::new(place.x + 3.0, place.y + place.height / 2.0 - 6.0, place.width - 6.0, 12.0);
    let brightness = |pixel: &[u8]| {
        let part = |value: u8| (f32::from(value) / 255.0).powf(2.2);
        0.2126 * part(pixel[2]) + 0.7152 * part(pixel[1]) + 0.0722 * part(pixel[0]) + 0.05
    };
    let mut colors: HashMap<&[u8], usize> = HashMap::new();
    for y in place.y as usize..place.bottom() as usize {
        for x in place.x as usize..place.right() as usize {
            let at = (y * picture.width as usize + x) * 4;
            *colors.entry(&picture.pixels[at..at + 4]).or_default() += 1;
        }
    }
    let ground = brightness(colors.iter().max_by_key(|(_, count)| **count).unwrap().0);
    let is_strong = |pixel: &[u8]| (brightness(pixel) / ground).max(ground / brightness(pixel)) > 3.0;
    colors.iter().filter(|(pixel, _)| is_strong(pixel)).map(|(_, count)| count).sum::<usize>() > 5
}

/// Whatever can be clicked has to be seen, whether it is selected, under the mouse, or neither.
fn look_at_everything(name: &str, theme: Theme, contrast: Option<Contrast>) {
    force_contrast(contrast);
    let mut test = Test::new();
    test.app.run(&test.ui, Command::Theme(theme));
    test.type_text("report");
    let look = |test: &mut Test, what: &str| {
        test.handle(Event::Paint);
        let picture = test.ui.picture().unwrap();
        for (place, spot) in &test.app.spots {
            assert!(is_visible(&picture, *place) || *spot == Spot::Scrollbar, "{name}, {what}: {spot:?}, over {:?}", test.app.hover);
        }
        if test.app.page == Page::Options {
            for at in 2..5 {
                let knobs = Rect::new(view::WIDTH - 72.0, view::row_top(&test.app, at) + 14.0, 40.0, 22.0);
                assert!(is_visible(&picture, knobs), "{name}, {what}: switch {at}");
            }
        }
    };
    for page in [Page::Search, Page::Table, Page::Options, Page::Help, Page::Drives] {
        if test.app.page != page {
            test.app.run(&test.ui, Command::Go(page));
        }
        test.settle();
        for row in 0..test.app.count().clamp(1, 9) {
            look(&mut test, &format!("{page:?} with {row}"));
            // On the selected line and on another one.
            let spots = if row < 2 { test.app.spots.clone() } else { Vec::new() };
            for (place, _) in spots {
                test.ui.send_move(place.x + place.width / 2.0, place.y + place.height / 2.0);
                test.catch_up();
                look(&mut test, &format!("{page:?} with {row}"));
            }
            if page == Page::Options {
                for command in [Command::ToggleHidden, Command::ToggleStart, Command::ToggleRemember] {
                    test.app.run(&test.ui, command);
                }
                look(&mut test, "other switches");
            }
            test.press(DOWN, NONE);
        }
        test.picture(&format!("g {name} {page:?}").to_lowercase());
    }
}

#[test]
fn everything_can_be_seen_in_every_theme() {
    let strong = |[background, text, accent, selected, on_selected]: [u32; 5]| {
        Some(Contrast { background, text, muted: text, accent, selected, on_selected })
    };
    let themes = [
        ("dark", Theme::Dark, None),
        ("light", Theme::Light, None),
        ("strong dark", Theme::Dark, strong([0x202020, 0xFFFFFF, 0x75E9FC, 0x8EE3F0, 0x263B50])),
        ("strong light", Theme::Light, strong([0xFFFAEF, 0x3D3D3D, 0x1C5E75, 0x903909, 0xFFF5E3])),
        ("strong black", Theme::Dark, strong([0x000000, 0xFFFFFF, 0x8080FF, 0xD6B4FD, 0x2B2B2B])),
    ];
    std::thread::scope(|scope| {
        for (name, theme, contrast) in themes {
            scope.spawn(move || look_at_everything(name, theme, contrast));
        }
    });
}

#[test]
fn a_forgotten_keyboard_layout_does_not_matter() {
    let mut test = Test::new();
    for (typed, meant) in [("цфеук", "water"), ("цфеукафдд", "waterfall"), ("сфдсг", "calcu"), ("ыгтыуе", "sunset"), ("зфзук", "paper")]
    {
        test.ui.recorded().layouts.insert(typed.into(), vec!["ghbdtn".into(), meant.into()]);
    }
    test.type_text("цфеук");
    assert_eq!(test.names(), ["Waterfall at dusk.jpg"]);
    assert_eq!((test.app.text.as_str(), test.app.reading.as_deref()), ("цфеук", Some("water")));
    test.picture("d other layout");
    // The table and the kinds understand the same.
    test.press(TAB, NONE);
    assert_eq!((test.app.count(), test.app.row(0).unwrap().name.as_str()), (1, "Waterfall at dusk.jpg"));
    test.press(TAB, NONE);
    test.press(b'4', CONTROL);
    assert_eq!(test.names(), ["Waterfall at dusk.jpg"]);
    test.press(b'3', CONTROL);
    assert!(test.names().is_empty() && test.app.reading.is_none());
    test.press(b'1', CONTROL);
    test.type_text("афдд");
    assert_eq!((test.names(), test.app.reading.as_deref()), (vec!["Waterfall at dusk.jpg".to_owned()], Some("waterfall")));
    // While the files change, too.
    test.press(0x74, NONE);
    assert_eq!((test.names().len(), test.app.reading.as_deref()), (1, Some("waterfall")));
    // Apps are found even if no file has such a name.
    test.write("сфдсг");
    assert_eq!((test.names(), test.app.reading.as_deref()), (vec!["Calculator".to_owned()], Some("calcu")));
    // What fits as it was typed is not doubted.
    test.app.local.apps.push(Program { name: "Зфзук".into(), id: "Other".into(), folder: None });
    test.write("зфзук");
    assert_eq!((test.names()[0].as_str(), test.app.reading.as_deref()), ("Зфзук", None));
    // If nothing helps, nothing changes.
    test.write("ыгтыуе");
    assert!(test.names().is_empty() && test.app.reading.is_none());
}

#[test]
fn only_keys_that_do_something_are_offered() {
    let mut test = Test::new();
    let hints = |test: &Test| view::hints(&test.app).into_iter().map(|(key, what)| format!("{key} {what}")).collect::<Vec<_>>();
    assert_eq!(hints(&test), ["Tab Browse all files", "F1 Help"]);
    test.type_text("annual report 2026");
    assert_eq!(hints(&test), ["Enter Open", "Ctrl+Enter Show in folder", "Tab Browse all"]);
    // Apps and settings have no folder.
    for (text, name) in [("report studio", "Report Studio"), ("bluetooth", "Bluetooth")] {
        test.write(text);
        assert!(test.names()[0].starts_with(name), "{:?}", test.names());
        assert_eq!(hints(&test), ["Enter Open", "Tab Browse all"]);
    }
    test.write("a");
    test.press(0x23, CONTROL);
    assert_eq!(hints(&test), ["Enter Show all"]);
    test.press(ENTER, NONE);
    assert_eq!(hints(&test), ["Enter Open", "Ctrl+Enter Show in folder", "Tab Best results"]);
}

#[test]
fn every_page_can_be_heard() {
    let mut test = Test::new();
    test.type_text("a");
    test.press(0x23, CONTROL);
    let all = test.app.count();
    assert!(test.said().starts_with("Show all ") && test.said().ends_with(&format!(" results, {all} of {all}")), "{}", test.said());
    test.press(ENTER, NONE);
    assert_eq!(test.app.page, Page::Table);
    assert!(test.said().contains(", 1 of "), "{}", test.said());
    test.letter('D');
    let drives = "Windows (C:), Up to date\nNTFS, 42 files and folders, 2 could not be read\n\
                  C:\\Users\\Sam\\Documents\\Damaged: the drive cannot read this place";
    assert!(test.said().starts_with(drives) && test.said().contains("\nData (D:), Up to date"), "{}", test.said());
    test.press(0x70, NONE);
    assert!(test.said().contains("ext:pdf: Only this type of file") && test.said().contains("Ctrl+Enter: Show in folder"));
    test.letter(188 as char);
    assert!(test.said().starts_with("Shortcut, Alt+Space"), "{}", test.said());
    // What has changed is said, too.
    for (command, said) in [
        (Command::ToggleStart, "Start with Windows, off. "),
        (Command::ToggleRemember, "Remember what I open, off. "),
        (Command::Theme(Theme::Light), "Colors, Light. "),
    ] {
        test.app.run(&test.ui, command);
        assert!(test.said().starts_with(said), "{}", test.said());
    }
    test.press(ESCAPE, NONE);
    test.type_text("xqzwk");
    assert_eq!(test.said(), "Nothing found. Try fewer letters or another word.");
    test.write("size:");
    assert!(test.said().starts_with("Something is missing in the filter. size: needs an amount"), "{}", test.said());
    // A line far away is said when it has arrived.
    test.write("");
    test.press(TAB, NONE);
    test.press(0x23, CONTROL);
    let all = view_count(test.app.count());
    assert!(test.said().ends_with(&format!(", {} of {all}", test.app.count())), "{}", test.said());
}

fn view_count(number: u64) -> String {
    crate::text::count(number)
}

#[test]
fn many_drives_and_problems_can_be_scrolled_through() {
    let pc = pc();
    let all = (0..200).map(|i| Unreadable { path: format!(r"C:\Damaged {i}"), reason: "it is damaged".into(), record: None });
    pc.drives.lock().unwrap()[0].0.meta.unreadable = all.collect();
    let mut test = Test::with(pc, None, 1.0);
    test.letter('D');
    let (count, lines) = (test.app.count(), test.app.lines());
    assert!(count > 200 && test.app.top == 0);
    let mut expect = |key: u8, keys: Keys, top: u64| {
        test.press(key, keys);
        assert_eq!(test.app.top, top);
    };
    expect(UP, NONE, 0);
    expect(DOWN, NONE, 1);
    expect(0x22, NONE, lines);
    expect(0x22, NONE, 2 * lines - 1);
    expect(0x21, NONE, lines);
    expect(0x23, CONTROL, count - lines);
    expect(DOWN, NONE, count - lines);
    expect(0x24, CONTROL, 0);
    test.press(0x22, NONE);
    assert!(test.said().starts_with(&format!(r"C:\Damaged {}: ", lines - 1 - 2)), "{}", test.said());
}

#[test]
fn the_service_may_come_and_go() {
    let mut test = Test::new();
    test.pc.is_up.store(false, SeqCst);
    test.type_text("report");
    // It stops, and a moment later it is not there any more.
    let why = test.app.lost.clone().unwrap();
    assert!(why.contains("stopped") || why.contains("not running"), "{why}");
    // Apps can still be found.
    assert_eq!(test.names(), ["Report Studio"]);
    test.press(TAB, NONE);
    assert_eq!(test.app.count(), 0);
    test.app.run(&test.ui, Command::Go(Page::Drives));
    test.settle();
    test.pc.is_up.store(true, SeqCst);
    std::thread::sleep(Duration::from_millis(1_200));
    test.settle();
    assert!(test.app.lost.is_none() && test.app.drives.len() == 2);
    test.press(ESCAPE, NONE);
    assert!(test.names().len() > 5, "{:?}", test.names());
}

#[test]
fn what_does_not_open_is_explained() {
    let mut test = Test::new();
    test.pc.is_broken.store(true, SeqCst);
    test.type_text("packing list");
    // The window comes back at once, with everything that was in it.
    test.press(ENTER, NONE);
    let is_back = |test: &Test| test.ui.is_visible() && test.ui.text() == "packing list" && test.names() == ["Packing list.txt"];
    assert!(is_back(&test) && test.message() == "Packing list.txt: this file is damaged", "{}", test.message());
    assert!(test.app.message().unwrap().is_bad);
    assert_eq!(test.said(), "Packing list.txt: this file is damaged");
    // After a click it does not even go away.
    let (x, y) = test.center(&Spot::Row(0));
    test.ui.send_double_click(x, y);
    test.settle();
    std::thread::sleep(Duration::from_millis(600));
    test.settle();
    assert!(is_back(&test) && test.message().ends_with("damaged") && test.ui.recorded().notes.is_empty());
    test.picture("h does not open");
    // In the table it stays with the same line.
    test.press(TAB, NONE);
    test.press(ENTER, NONE);
    assert!(test.ui.is_visible() && test.app.page == Page::Table && test.message().ends_with("damaged"));
    assert_eq!(test.app.row(test.app.selected).unwrap().name, "Packing list.txt");
    test.press(TAB, NONE);
    // Much later the user is doing something else, and must not be disturbed.
    test.pc.time_to_open.store(2_100, SeqCst);
    test.press(ENTER, NONE);
    assert!(!test.ui.is_visible());
    assert_eq!(test.ui.recorded().notes, ["This could not be opened: Packing list.txt: this file is damaged"]);
}

#[test]
fn a_new_shortcut_is_kept_only_if_it_is_free() {
    let folder = temporary("shortcut");
    let mut test = Test::with(pc(), Some(folder.clone()), 1.0);
    assert_eq!(test.ui.recorded().hotkey, Some(Hotkey::ALT_SPACE));
    test.letter(188 as char);
    assert_eq!(test.app.page, Page::Options);
    test.press(ENTER, NONE);
    assert!(test.app.is_recording && test.ui.recorded().hotkey.is_none());
    // A single letter would make typing impossible.
    test.press(b'K', NONE);
    assert!(!test.app.is_recording && test.ui.recorded().hotkey == Some(Hotkey::ALT_SPACE), "{}", test.message());
    let new = Hotkey { control: true, alt: true, shift: false, win: false, code: b'K' };
    test.click_on(Command::Shortcut);
    test.press(b'K', Keys { control: true, alt: true, shift: false });
    assert_eq!(test.ui.recorded().hotkey, Some(new));
    // Another program has this one.
    test.ui.recorded().taken.push(Hotkey { shift: true, ..new });
    test.click_on(Command::Shortcut);
    test.press(b'K', Keys { control: true, alt: true, shift: true });
    assert!(test.message().contains("belongs to another program"));
    assert_eq!(test.ui.recorded().hotkey, Some(new));
    // With this one, many people type a letter.
    let letter = Hotkey { code: b'Q', ..new };
    test.ui.recorded().typed.insert(letter, '@');
    test.click_on(Command::Shortcut);
    test.press(b'Q', Keys { control: true, alt: true, shift: false });
    assert_eq!((test.ui.recorded().hotkey, test.message()), (Some(new), "Ctrl+Alt+Q types @ on your keyboard".into()));
    drop(test);
    assert_eq!(Options::load(&folder).unwrap().hotkey, new);
    std::fs::remove_dir_all(folder).unwrap();
}

#[test]
fn a_shortcut_of_another_program_is_explained() {
    let mut test = Test::new();
    test.app.options.hotkey = Hotkey { control: true, alt: true, shift: false, win: false, code: b'J' };
    test.settle();
    test.picture("h another shortcut");
    test.letter(188 as char);
    let shortcut = |test: &Test| view::choices(&test.app).swap_remove(0).text;
    assert_eq!(shortcut(&test), "Opens this window from anywhere. Ctrl+Alt+J belongs to another program.");
    test.picture("h another shortcut in the options");
    // It may be free by now.
    test.press(ENTER, NONE);
    test.press(b'J', Keys { control: true, alt: true, shift: false });
    assert_eq!(test.message(), "Ctrl+Alt+J opens RustySeek now");
    assert_eq!(shortcut(&test), "Opens this window from anywhere, except from games that fill the screen");
}

/// A program for backups may hold a file at the moment of the start.
#[test]
fn files_that_cannot_be_read_are_kept() {
    use std::os::windows::fs::OpenOptionsExt;
    let folder = temporary("held");
    Options { show_hidden: false, ..Options::default() }.save(&folder).unwrap();
    let path = std::fs::read_dir(&folder).unwrap().next().unwrap().unwrap().path();
    let held = std::fs::File::options().read(true).share_mode(0).open(path).unwrap();
    let mut test = Test::with(pc(), Some(folder.clone()), 1.0);
    assert!(test.message().contains("cannot be read") && test.app.options.show_hidden);
    drop(held);
    test.letter('H');
    drop(test);
    assert!(!Options::load(&folder).unwrap().show_hidden);
    std::fs::remove_dir_all(folder).unwrap();
}

#[test]
fn escape_goes_back_and_then_closes() {
    let mut test = Test::new();
    test.type_text("rain");
    test.press(DOWN, NONE);
    // There is nothing to go back to.
    test.press(0x25, ALT);
    assert_eq!((test.app.page, test.app.selected), (Page::Search, 1));
    for (letter, page) in [('D', Page::Drives), (188 as char, Page::Options)] {
        test.letter(letter);
        assert_eq!(test.app.page, page);
        test.press(ESCAPE, NONE);
        assert_eq!((test.app.page, test.app.text.as_str()), (Page::Search, "rain"));
    }
    test.press(0x70, NONE);
    assert_eq!(test.app.page, Page::Help);
    // An example is tried at once.
    test.click_on(Command::Type("ext:pdf"));
    assert!(test.app.page == Page::Search && test.app.text == "ext:pdf" && test.names().iter().all(|name| name.ends_with(".pdf")));
    // Whatever was chosen before.
    test.press(b'4', CONTROL);
    test.press(0x70, NONE);
    test.click_on(Command::Type("ext:pdf"));
    assert!(test.app.kind == 0 && !test.names().is_empty());
    test.press(ESCAPE, NONE);
    assert!(!test.ui.is_visible());
    // Soon after, the text is still there and selected, so that typing replaces it.
    test.handle(Event::Hotkey);
    test.settle();
    assert_eq!(test.app.text, "ext:pdf");
    test.type_text("rain");
    assert_eq!(test.app.text, "rain");
}

#[test]
fn nothing_is_remembered_against_the_will_of_the_user() {
    let folder = temporary("memory");
    let mut test = Test::with(pc(), Some(folder.clone()), 1.0);
    test.app.run(&test.ui, Command::ToggleRemember);
    test.type_text("packing list");
    test.press(ENTER, NONE);
    assert!(test.app.local.history.all.is_empty());
    test.app.run(&test.ui, Command::ToggleRemember);
    for text in ["packing list", "rain on", "calculator"] {
        test.handle(Event::Hotkey);
        test.settle();
        test.write(text);
        test.press(ENTER, NONE);
    }
    assert_eq!(test.app.local.history.all.len(), 3);
    test.handle(Event::Hotkey);
    test.settle();
    // One of them.
    let first = test.names()[0].clone();
    test.app.run(&test.ui, Command::Forget);
    test.settle();
    assert!(test.names().len() == 2 && !test.names().contains(&first));
    test.app.run(&test.ui, Command::ForgetAll);
    test.app.run(&test.ui, Command::ForgetAll);
    test.settle();
    assert!(test.names().is_empty());
    drop(test);
    let test = Test::with(pc(), Some(folder.clone()), 1.0);
    assert!(test.names().is_empty());
    drop(test);
    std::fs::remove_dir_all(folder).unwrap();
}

/// Presses, clicks and types at random while the service comes and goes. [`Test::check`] looks after
/// each step. For other steps than usual, the variable RUSTYSEEK_SEED can hold any number.
#[test]
fn nothing_random_breaks_the_window() {
    let first: u64 = std::env::var("RUSTYSEEK_SEED").ok().and_then(|number| number.parse().ok()).unwrap_or(0);
    std::thread::scope(|scope| (first..first + 8).for_each(|seed| _ = scope.spawn(move || be_wild(seed))));
}

fn be_wild(seed: u64) {
    {
        let mut random = synth::Random::new(seed);
        let mut test = Test::new();
        let texts = ["report", " ", "a", "size:>1", "*", "ext:", "\"", "!", "ö", "😀", "C:\\", "modified:today", "\\\\", "kind:folder "];
        let codes = [UP, DOWN, 0x21, 0x22, 0x23, 0x24, ENTER, ESCAPE, TAB, 0x08, 0x2E, 0x70, 0x74, 0x5D, 0x25];
        for _ in 0..350 {
            if !test.ui.is_visible() {
                test.handle(Event::Hotkey);
            }
            match random.below(12) {
                0..3 => random.pick(&texts).to_owned().chars().for_each(|letter| test.ui.type_character(letter)),
                3..6 => {
                    let keys = Keys { control: random.below(3) == 0, shift: random.below(6) == 0, alt: random.below(12) == 0 };
                    let code = if random.below(3) == 0 { b'A' + random.below(26) as u8 } else { codes[random.below(codes.len())] };
                    test.ui.send_key(code, keys);
                }
                6..9 if !test.app.spots.is_empty() => {
                    let (place, _) = test.app.spots[random.below(test.app.spots.len())];
                    let (x, y) = (place.x + place.width * 0.4, place.y + place.height * 0.6);
                    test.ui.send_move(x, y);
                    match random.below(4) {
                        0 => test.ui.send_double_click(x, y),
                        1 => test.ui.send_right_click(x, y),
                        _ => test.ui.send_click(x, y),
                    }
                }
                9 => {
                    let answer = random.below(24) as u32;
                    test.ui.recorded().answers.push_back(answer);
                    test.handle(Event::Wheel(random.below(40) as f32 - 20.0));
                }
                10 => {
                    let is_up = random.below(3) > 0;
                    test.pc.is_up.store(is_up, SeqCst);
                    test.pc.delay.store(random.below(8) as u64, SeqCst);
                    test.pc.changes.fetch_add(1, SeqCst);
                }
                _ => {
                    let events = [
                        Event::Deactivated,
                        Event::Show,
                        Event::TrayClick(true),
                        Event::TrayClick(false),
                        Event::Theme,
                        Event::MouseLeave,
                        Event::Hotkey,
                    ];
                    test.handle(events[random.below(events.len())].clone());
                }
            }
            while let Some(event) = test.ui.next_event(Duration::from_millis(random.below(3) as u64)) {
                test.handle(event);
            }
        }
        // It still works.
        test.pc.is_up.store(true, SeqCst);
        test.pc.delay.store(0, SeqCst);
        test.app.run(&test.ui, Command::Go(Page::Help));
        test.handle(Event::Hotkey);
        std::thread::sleep(Duration::from_millis(700));
        if !test.ui.is_visible() {
            test.handle(Event::Hotkey);
        }
        test.settle();
        if !test.app.options.show_hidden {
            test.letter('H');
        }
        test.press(b'1', CONTROL);
        test.write("waterfall at dusk");
        assert_eq!(test.names().first().map(String::as_str), Some("Waterfall at dusk.jpg"), "seed {seed}: {:?}", test.app.lost);
    }
}
