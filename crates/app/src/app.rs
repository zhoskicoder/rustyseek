//! What the window shows and what happens when keys are pressed. Nothing here waits for a drive, the
//! service or the shell.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rustyseek_core::query::filters_in;
use rustyseek_core::{Query, name};
use rustyseek_gui::{Event, Hotkey, IconOf, Key, Keys, MenuItem, Picture, Rect, Ui, Verb};
use rustyseek_win::WindowsZone;
use rustyseek_wire::{Drive, Found, Item, Order, Search, State};

use crate::filter;
use crate::link::{Answer, Ask, Connect, Link};
use crate::measure::Measure;
use crate::rows::{Local, Row};
use crate::store::{History, Options, Target, Theme};
use crate::text::count;
use crate::view::{self, Spot};
use crate::workers::{Done, Icons, Shell, Task, Worker, do_apart};

/// The buttons under the text box, and what they add to the query.
pub const KINDS: [(&str, &str); 7] = [
    ("All", ""),
    ("Folders", "kind:folders"),
    ("Documents", "kind:documents"),
    ("Pictures", "kind:pictures"),
    ("Videos", "kind:videos"),
    ("Music", "kind:music"),
    ("Programs", "kind:programs"),
];

pub const WEBSITE: &str = "https://github.com/zhoskicoder/rustyseek";

/// How many results to ask for.
const RESULTS: u32 = 100;
/// How many lines of a long list to ask for at once, and how many such pages to keep.
pub const PAGE: u64 = 200;
const MOST_PAGES: usize = 30;
const MOST_RECENT: usize = 30;

const TICK: u32 = 1;
const STEP: u32 = 2;
const LEAVE: u32 = 3;
/// When the window is opened after this time, it is about something else.
const FORGET_TEXT: Duration = Duration::from_secs(60);
/// How long the end of the program waits for its two small files.
const TIME_TO_SAVE: Duration = Duration::from_secs(3);
/// How long a message stays.
const MESSAGE: Duration = Duration::from_secs(5);
const READ_APPS_AGAIN: Duration = Duration::from_secs(120);
/// Sorting a million files again and again would keep the processor busy.
const REFRESH_LIST: Duration = Duration::from_secs(10);
/// Nothing may move while somebody is about to click.
pub const CALM: Duration = Duration::from_millis(1_500);
/// After a click the window stays a moment. The second click of a double click must not hit whatever is
/// behind it.
const LINGER: u32 = 500;
/// A click on the icon next to the clock takes the keyboard from the window, which hides it, and ends this soon.
const CLICK: Duration = Duration::from_millis(500);
/// Whoever learns this soon that something could not be opened is still looking at the same place.
const STILL_HERE: Duration = Duration::from_secs(2);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Page {
    /// The best results.
    Search,
    /// A table of everything that fits.
    Table,
    Drives,
    Options,
    Help,
}

/// Everything that can be done, whether with a key, a button or a menu.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Command {
    // With the selected result.
    Open,
    OpenAsAdmin,
    Reveal,
    Copy,
    CopyFile,
    Properties,
    Forget,
    RowMenu,
    // About what is shown.
    Kind(usize),
    ToggleTable,
    ShowAll,
    SortBy(Order),
    SortMenu,
    FilterMenu,
    SetFilter(&'static str, String),
    RemoveFilters,
    ToggleHidden,
    Type(&'static str),
    Go(Page),
    // Options.
    Shortcut,
    Theme(Theme),
    NextTheme,
    ToggleStart,
    ToggleRemember,
    ForgetAll,
    Website,
    ShowWindow,
    Quit,
}

/// What the other threads have to say.
enum News {
    Answer(Answer),
    Icon(IconOf, u32, Option<Picture>),
    Done(Done),
}

/// What the mouse button was pressed on.
struct Pressed {
    spot: Spot,
    /// It was the second click.
    is_double: bool,
    /// What was on that line.
    target: Option<Target>,
    /// How far below the upper end of the part of the scrollbar that moves.
    grip: f32,
}

pub struct Table {
    /// The number of the list, once it is there.
    pub list: Option<u32>,
    pub total: u64,
    pub pages: HashMap<u64, Vec<Option<Item>>>,
    asked: HashSet<u64>,
    pub order: Order,
    pub reverse: bool,
    made: Option<Instant>,
}

impl Table {
    /// Where something is in the pages that are here.
    fn find(&self, target: &Target) -> Option<u64> {
        let Target::File(path) = target else { return None };
        self.pages.iter().find_map(|(page, items)| {
            let at = items.iter().position(|item| item.as_ref().is_some_and(|item| item.path == *path))?;
            Some(page * PAGE + at as u64)
        })
    }
}

impl Default for Table {
    fn default() -> Self {
        Self { list: None, total: 0, pages: HashMap::new(), asked: HashSet::new(), order: Order::Name, reverse: false, made: None }
    }
}

/// Something to tell the user at the lower left.
pub struct Message {
    pub text: String,
    at: Instant,
    /// Something did not work.
    pub is_bad: bool,
}

/// What the program needs from outside.
pub struct Setup {
    /// Where choices and history are kept. Without a folder they are forgotten at the end.
    pub folder: Option<PathBuf>,
    pub connect: Connect,
    pub shell: Arc<dyn Shell>,
    pub is_hidden: bool,
    pub measure: Option<PathBuf>,
}

pub struct App {
    folder: Option<PathBuf>,
    pub options: Options,
    pub local: Local,
    link: Link,
    pub icons: Icons,
    shell: Arc<dyn Shell>,
    /// Looks things up.
    helper: Worker,
    /// Saves what was chosen and opened.
    keeper: Worker,
    news: Receiver<News>,
    /// For the threads that open something.
    tell: Sender<News>,
    pub zone: WindowsZone,
    pub uses_24_hours: bool,

    pub page: Page,
    /// Index into [`KINDS`].
    pub kind: usize,
    pub text: String,
    /// What the same keys mean in other keyboard layouts.
    others: Vec<String>,
    /// The one of them that the results are for, if there is nothing for the text itself.
    pub reading: Option<String>,
    /// What the results are for.
    pub query: Query,
    /// The number of the last question, when it was asked, and of the last one that has been answered.
    asked: u64,
    asked_at: Instant,
    answered: u64,
    /// The last question was the same as the one before.
    is_refresh: bool,
    /// What was selected at that time, and the first line on the screen.
    asked_lines: [u64; 2],
    /// Files have changed since the last question.
    is_stale: bool,
    /// Enter was pressed before the results for the last letter were there.
    pending: Option<Command>,
    /// From asking to having the answer.
    pub took: Duration,
    pub found: Found,
    is_unfinished: bool,
    pub rows: Vec<Row>,
    pub table: Table,
    pub selected: u64,
    /// The first line on the screen.
    pub top: u64,
    wheel: f32,

    pub drives: Vec<Drive>,
    pub unreadable: HashMap<String, Vec<(String, String)>>,
    changes: u64,
    /// Why there is no service.
    pub lost: Option<String>,
    message: Option<Message>,
    apps_read: Option<Instant>,

    /// What was drawn where, for the mouse.
    pub spots: Vec<(Rect, Spot)>,
    pub hover: Option<Spot>,
    pressed: Option<Pressed>,
    /// What the button was pressed on the last time, and what was on that line.
    last_press: Option<(Spot, Option<Target>)>,
    /// When the user has last moved something, whether the mouse or the selection.
    moved: Option<Instant>,
    mouse_at: (f32, f32),
    /// The command comes from a click, so the window should stay a moment.
    is_by_mouse: bool,
    /// The work is done, and the window hides in a moment.
    is_leaving: bool,
    hidden_at: Option<Instant>,
    /// The same, until the icon next to the clock is clicked.
    closed_at: Option<Instant>,
    /// When something was opened last.
    left_at: Option<Instant>,
    /// A screen reader waits for the selected line, which is on its way.
    is_silent: bool,
    /// When the user was asked whether everything should be forgotten.
    asked_to_forget: Option<Instant>,
    /// The key combination that works.
    pub hotkey: Option<Hotkey>,
    pub is_recording: bool,
    measure: Option<Measure>,
}

/// How other threads talk to the window.
fn teller(ui: &Ui, news: &Sender<News>) -> impl Fn(News) + Clone + Send + 'static {
    let (waker, news) = (ui.waker(), news.clone());
    move |one| {
        // Without a receiver the program is ending.
        if news.send(one).is_ok() {
            waker.wake();
        }
    }
}

pub fn now() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |time| time.as_secs() as i64)
}

impl App {
    pub fn start(ui: &Ui, setup: Setup) -> Result<Self, String> {
        let Setup { mut folder, connect, shell, is_hidden, measure } = setup;
        let saved = folder.as_deref().map(|folder| Ok((Options::load(folder)?, History::load(folder)?))).transpose();
        let is_unreadable = saved.as_ref().is_err_and(|_: &std::io::Error| true);
        if is_unreadable {
            // Whatever is in the way must not cost the user their files, so they stay as they are.
            folder = None;
        }
        let (options, history) = saved.ok().flatten().unwrap_or_default();
        let (sender, news) = channel();
        let tell = teller(ui, &sender);
        let no_thread = |error| format!("Windows gives this program no thread: {error}");
        let link = Link::start(connect, {
            let tell = tell.clone();
            move |answer| tell(News::Answer(answer))
        });
        let icons = Icons::start({
            let tell = tell.clone();
            move |of, pixels, picture| tell(News::Icon(of, pixels, picture))
        });
        let worker = |name, patience| {
            let tell = tell.clone();
            Worker::start(name, patience, shell.clone(), move |done| tell(News::Done(done)))
        };
        let mut app = Self {
            link: link.map_err(no_thread)?,
            icons: icons.map_err(no_thread)?,
            helper: worker("helper", Duration::ZERO).map_err(no_thread)?,
            keeper: worker("keeper", TIME_TO_SAVE).map_err(no_thread)?,
            shell,
            folder,
            options,
            local: Local { history, ..Local::default() },
            news,
            tell: sender,
            zone: WindowsZone,
            uses_24_hours: rustyseek_gui::uses_24_hours(),
            page: Page::Search,
            kind: 0,
            text: String::new(),
            others: Vec::new(),
            reading: None,
            query: Query::default(),
            asked: 0,
            asked_at: Instant::now(),
            answered: 0,
            is_refresh: false,
            asked_lines: [0; 2],
            is_stale: false,
            pending: None,
            took: Duration::ZERO,
            found: Found::default(),
            is_unfinished: false,
            rows: Vec::new(),
            table: Table::default(),
            selected: 0,
            top: 0,
            wheel: 0.0,
            drives: Vec::new(),
            unreadable: HashMap::new(),
            changes: 0,
            lost: None,
            message: None,
            apps_read: None,
            spots: Vec::new(),
            hover: None,
            pressed: None,
            last_press: None,
            moved: None,
            mouse_at: (0.0, 0.0),
            is_by_mouse: false,
            is_leaving: false,
            hidden_at: None,
            closed_at: None,
            left_at: None,
            is_silent: false,
            asked_to_forget: None,
            hotkey: None,
            is_recording: false,
            measure: measure.map(Measure::new),
        };
        ui.set_size(view::WIDTH, view::HEIGHT);
        ui.place_text(view::TEXT, view::TEXT_SIZE);
        ui.set_hint("Search files, apps and settings");
        app.use_theme(ui);
        app.read_apps();
        app.link.ask(Ask::Status);
        if app.measure.is_some() {
            ui.set_timer(STEP, Some(1_500));
        } else {
            ui.set_tray(Some("RustySeek"));
            app.use_hotkey(ui, is_hidden);
        }
        if !is_hidden {
            app.show(ui);
        }
        if is_unreadable {
            app.complain(ui, "Your settings cannot be read at the moment, so changes are not kept");
        }
        Ok(app)
    }

    /// The chosen key combination, if another program has it.
    pub fn taken_hotkey(&self) -> Option<Hotkey> {
        Some(self.options.hotkey).filter(|wanted| self.hotkey != Some(*wanted))
    }

    /// Takes the chosen key combination, or another one if a program has it already.
    fn use_hotkey(&mut self, ui: &Ui, is_hidden: bool) {
        let wanted = self.options.hotkey;
        let others = Hotkey::COMMON.into_iter().filter(|key| *key != wanted);
        self.hotkey = std::iter::once(wanted).chain(others).find(|key| ui.set_hotkey(Some(*key)));
        match self.hotkey {
            Some(key) if key == wanted => {}
            Some(key) => {
                let text = format!("{} belongs to another program, so {} opens RustySeek", wanted.name(), key.name());
                if is_hidden {
                    ui.notify("RustySeek", &text);
                }
                self.say(ui, &text);
            }
            None => ui.notify("RustySeek", "Other programs use all usual shortcuts. Click this icon to open RustySeek."),
        }
        ui.set_tray(Some(&self.hotkey.map_or("RustySeek".into(), |key| format!("RustySeek ({})", key.name()))));
    }

    /// Tries what was pressed on the page with the options.
    fn use_recorded(&mut self, ui: &Ui, key: Option<Hotkey>) {
        self.is_recording = false;
        let before = self.hotkey;
        let result = key.map_or(Ok("The shortcut stays as it is".into()), |key| self.change_hotkey(ui, key));
        if self.hotkey == before {
            ui.set_hotkey(before);
        }
        match result {
            Ok(text) => self.say(ui, &text),
            Err(problem) => self.complain(ui, &problem),
        }
        ui.redraw();
    }

    /// Returns what has changed, or what is wrong with this combination.
    fn change_hotkey(&mut self, ui: &Ui, key: Hotkey) -> Result<String, String> {
        let name = key.name();
        if let Some(problem) = key.problem() {
            return Err(problem.into());
        }
        if let Some(letter) = ui.typed_by(key) {
            return Err(format!("{name} types {letter} on your keyboard"));
        }
        if !ui.set_hotkey(Some(key)) {
            return Err(format!("{name} belongs to another program"));
        }
        self.hotkey = Some(key);
        self.options.hotkey = key;
        self.save_options();
        ui.set_tray(Some(&format!("RustySeek ({name})")));
        Ok(format!("{name} opens RustySeek now"))
    }

    pub fn is_dark(&self) -> bool {
        match self.options.theme {
            Theme::System => rustyseek_gui::is_dark(),
            Theme::Light => false,
            Theme::Dark => true,
        }
    }

    fn use_theme(&mut self, ui: &Ui) {
        self.uses_24_hours = rustyseek_gui::uses_24_hours();
        let colors = view::colors(self.is_dark());
        ui.set_colors(self.is_dark(), colors.text, colors.background, colors.muted, colors.accent, colors.line);
        ui.redraw();
    }

    pub fn handle(&mut self, ui: &Ui, event: Event) {
        match event {
            Event::Paint => self.paint(ui),
            Event::Text => self.read_text(ui),
            Event::Key(key, keys) => self.press_key(ui, key, keys),
            Event::Hotkey => {
                if ui.is_visible() && ui.is_active() && !self.is_leaving {
                    self.hide(ui);
                } else {
                    self.show(ui);
                }
            }
            Event::Recorded(key) => self.use_recorded(ui, key),
            Event::Show => self.show(ui),
            Event::TrayClick(false) => {
                // The icon closes the window too, like the keys.
                let has_closed = self.closed_at.take().is_some_and(|at| at.elapsed() < CLICK);
                if !has_closed {
                    self.show(ui);
                }
            }
            Event::TrayClick(true) => self.tray_menu(ui),
            Event::Wake => {
                while let Ok(news) = self.news.try_recv() {
                    self.hear(ui, news);
                }
            }
            Event::Timer(TICK) => self.tick(ui),
            Event::Timer(LEAVE) => self.hide(ui),
            Event::Timer(STEP) => self.measure_step(ui),
            Event::Timer(_) => {}
            Event::MouseMove(x, y) => self.move_mouse(ui, x, y),
            Event::MouseLeave => self.set_hover(ui, None),
            Event::Press { x, y, is_double } => self.press_mouse(ui, x, y, is_double),
            Event::Release(at) => self.release_mouse(ui, at),
            Event::RightClick(x, y) => {
                if let Some(Spot::Row(row) | Spot::OnRow(row, _)) = self.spot(x, y)
                    && !self.is_leaving
                    && self.row(row).is_some()
                {
                    self.selected = row;
                    self.pending = None;
                    self.paint(ui);
                    self.row_menu(ui, (x, y));
                }
            }
            Event::Wheel(lines) => {
                // The lines of the best results are twice as high.
                self.wheel += if self.page == Page::Search { lines / 2.0 } else { lines };
                let whole = self.wheel.trunc();
                self.wheel -= whole;
                self.moved = Some(Instant::now());
                self.scroll_to(ui, self.top.saturating_add_signed(whole as i64));
            }
            Event::Deactivated | Event::Close => {
                if self.measure.is_none() {
                    self.hide(ui);
                }
            }
            Event::Theme => self.use_theme(ui),
            Event::Quit => ui.quit(),
        }
    }

    // Showing and hiding.

    fn show(&mut self, ui: &Ui) {
        if ui.is_visible() && !self.is_leaving {
            return ui.activate();
        }
        self.hide(ui);
        if self.hidden_at.take().is_none_or(|at| at.elapsed() > FORGET_TEXT) {
            self.reset(ui);
        } else if self.page == Page::Table {
            // The service has forgotten the list.
            self.search(ui, true);
        }
        self.icons.forget_missing();
        if self.apps_read.is_none_or(|at| at.elapsed() > READ_APPS_AGAIN) {
            self.read_apps();
        }
        let files = self.local.history.all.iter().filter_map(|opened| match &opened.target {
            Target::File(path) => Some(path.clone()),
            _ => None,
        });
        self.helper.give(Task::Check(files.collect()));
        self.link.ask(Ask::Status);
        self.renew(ui);
        ui.show(|ui| self.paint(ui));
        if let Some(measure) = &mut self.measure {
            measure.shown(ui);
        }
        ui.select_all();
        ui.set_timer(TICK, Some(1_000));
    }

    fn hide(&mut self, ui: &Ui) {
        ui.set_timer(LEAVE, None);
        let is_leaving = std::mem::take(&mut self.is_leaving);
        if !ui.is_visible() {
            return;
        }
        ui.hide();
        ui.set_timer(TICK, None);
        // After something was opened the next search begins with an empty text.
        self.hidden_at = (!is_leaving).then(Instant::now);
        self.closed_at = self.hidden_at;
        self.pressed = None;
        self.last_press = None;
        self.asked_to_forget = None;
        self.hover = None;
        self.message = None;
        self.pending = None;
        self.stop_recording(ui);
        self.forget_list();
        match self.page {
            Page::Search => {}
            // Nobody waits for the list any more. The service may not even have been asked for it.
            Page::Table => self.answered = self.asked,
            Page::Drives | Page::Options | Page::Help => {
                self.page = Page::Search;
                self.search(ui, false);
            }
        }
    }

    /// As after the start.
    fn reset(&mut self, ui: &Ui) {
        self.forget_list();
        self.table = Table::default();
        self.page = Page::Search;
        self.kind = 0;
        ui.set_text("");
        self.text.clear();
        self.search(ui, false);
    }

    fn read_apps(&mut self) {
        self.apps_read = Some(Instant::now());
        self.helper.give(Task::ReadApps);
    }

    pub fn paint(&mut self, ui: &Ui) {
        if !ui.is_visible() {
            return;
        }
        self.load_pages();
        let since = Instant::now();
        ui.paint(|canvas| view::draw(self, canvas, ui.scale()));
        let is_answered = self.is_answered();
        if let Some(measure) = self.measure.as_mut().filter(|_| is_answered) {
            let found = &self.found;
            measure.painted(found.total + found.similar, Duration::from_micros(found.micros.into()), since.elapsed());
        }
        // Something else may be under the mouse now.
        if self.hover.is_some() {
            let (x, y) = self.mouse_at;
            self.set_hover(ui, self.spot(x, y));
        }
    }

    fn say(&mut self, ui: &Ui, message: &str) {
        ui.announce(message);
        self.message = Some(Message { text: message.into(), at: Instant::now(), is_bad: false });
    }

    /// Says why something did not work.
    fn complain(&mut self, ui: &Ui, message: &str) {
        ui.announce(message);
        self.message = Some(Message { text: message.into(), at: Instant::now(), is_bad: true });
    }

    pub fn message(&self) -> Option<&Message> {
        self.message.as_ref().filter(|message| message.at.elapsed() < MESSAGE)
    }

    // Asking and hearing.

    /// How many threads are opening something, together with the window and its two workers.
    #[cfg(test)]
    pub fn users_of_shell(&self) -> usize {
        Arc::strong_count(&self.shell)
    }

    /// For a test that waits in vain.
    #[cfg(test)]
    pub fn what_is_missing(&self) -> String {
        let (pages, asked): (Vec<_>, _) = (self.table.pages.keys().collect(), &self.table.asked);
        let place = format!("{:?}, line {} from {} of {}", self.page, self.selected, self.top, self.count());
        let icons = if self.icons.is_idle() { "all" } else { "not all" };
        format!("answered {} of {}, {icons} icons, {place}, pages {pages:?}, asked {asked:?}, {:?}", self.answered, self.asked, self.lost)
    }

    pub fn is_answered(&self) -> bool {
        self.answered == self.asked
    }

    fn read_text(&mut self, ui: &Ui) {
        let text = ui.text();
        if text == self.text {
            return;
        }
        if text.is_empty() || self.text.is_empty() {
            ui.redraw_text();
        }
        self.text = text;
        if !matches!(self.page, Page::Search | Page::Table) {
            self.page = Page::Search;
        }
        self.message = None;
        self.search(ui, false);
        if self.is_answered() {
            ui.redraw();
        }
    }

    /// Changes the text as if the user had typed it.
    fn write_text(&mut self, ui: &Ui, text: &str) {
        ui.set_text(text);
        self.read_text(ui);
        ui.redraw();
    }

    /// Whether there is nothing to search for.
    pub fn is_blank(&self) -> bool {
        self.text.trim().is_empty() && self.kind == 0
    }

    /// Whether there is nothing but a filter without its value. Showing every file would help nobody.
    pub fn is_unfinished(&self) -> bool {
        self.is_unfinished
    }

    /// Shows the last answer from now on.
    fn take(&mut self, mut found: Found) {
        let by_service = usize::from(found.reading).checked_sub(1).and_then(|at| self.others.get(at));
        self.reading = by_service.cloned();
        if self.reading.is_none() && found.total == 0 && self.kind == 0 && self.page == Page::Search {
            // There is no such file, but there may be an app.
            self.reading = self.others.iter().find(|text| self.local.knows(&self.parse(text))).cloned();
            if self.reading.is_some() {
                found = Found::default();
            }
        }
        self.query = self.parse(self.reading.as_ref().unwrap_or(&self.text));
        self.is_unfinished = !self.query.notes.is_empty() && self.query.is_empty() && self.kind == 0;
        self.found = found;
    }

    fn parse(&self, text: &str) -> Query {
        Query::parse(text, now(), &self.zone)
    }

    /// Asks for what the window should show now. `is_refresh` if only the files may have changed.
    fn search(&mut self, ui: &Ui, is_refresh: bool) {
        if !is_refresh {
            self.pending = None;
        }
        // As long as there is no answer for a new text, the list is still that of the text before.
        self.is_refresh = is_refresh && (self.is_answered() || self.is_refresh);
        if !self.is_refresh {
            self.selected = 0;
            self.top = 0;
        }
        self.asked_lines = [self.selected, self.top];
        self.is_stale = false;
        self.asked += 1;
        self.asked_at = Instant::now();
        // Whoever has found an app or a setting has not forgotten to switch the keyboard layout.
        let is_known = self.kind == 0 && self.local.knows(&self.parse(&self.text));
        let filters: Vec<_> = filters_in(&self.text).into_iter().map(|(place, _)| place).collect();
        self.others = if is_known { Vec::new() } else { ui.in_other_layouts(&self.text, &filters) };
        let filter = KINDS[self.kind].1;
        // The text comes last, because a quotation mark in it may still be open.
        let whole = |text: &String| if filter.is_empty() { text.clone() } else { format!("{filter} {text}") };
        let (text, others) = (whole(&self.text), self.others.iter().map(whole).collect());
        let search = Search { text, others, show_hidden: self.options.show_hidden, limit: RESULTS, ..Search::default() };
        let is_local = !matches!(self.page, Page::Search | Page::Table) || self.page == Page::Search && self.is_blank();
        if is_local || self.lost.is_some() {
            // Without the service there are still apps. The question is asked again as soon as it is back.
            self.answered = self.asked;
            self.take(Found::default());
            self.mix();
        }
        match self.page {
            _ if is_local => {}
            // The newest pictures, for example.
            Page::Search if self.text.trim().is_empty() => self.link.ask(Ask::Search(self.asked, Search { order: Order::Date, ..search })),
            Page::Table => {
                let Table { order, reverse, list, .. } = self.table;
                // Even if the service does not know the list any more, it can begin where the user is.
                let before = self.is_refresh.then(|| (list.unwrap_or(0), self.asked_lines));
                self.link.ask(Ask::List(self.asked, Search { order, reverse, limit: PAGE as u32, ..search }, before));
            }
            _ => self.link.ask(Ask::Search(self.asked, search)),
        }
    }

    /// Makes the list from the last answer.
    fn mix(&mut self) {
        if self.page != Page::Search {
            return self.clamp();
        }
        let before = self.rows.get(self.selected as usize).map(|row| row.target.clone()).filter(|_| self.is_refresh);
        let was_visible = self.is_on_screen(self.selected);
        self.rows = if self.is_blank() {
            self.local.recent(MOST_RECENT, now())
        } else if self.kind == 0 {
            self.local.mix(&self.query, &self.found.items, now())
        } else {
            self.found.items.iter().map(Row::of_item).collect()
        };
        // The selection stays with the file, not with the line.
        if let Some(at) = before.and_then(|target| self.rows.iter().position(|row| row.target == target)) {
            self.selected = at as u64;
        }
        self.clamp();
        if was_visible {
            self.scroll_to_selected();
        }
    }

    /// Stays with the same files after the table has been made again. `target` is what was selected, and
    /// `lines` are the new places of the [two lines](Self::asked_lines) that the question was about.
    fn follow(&mut self, target: Option<&Target>, lines: [Option<u64>; 2]) {
        let was_visible = self.is_on_screen(self.selected);
        // The user may have moved on since then.
        let moved = |now: u64, then: u64, new: Option<u64>| new.map_or(now, |new| new.saturating_add_signed(now as i64 - then as i64));
        let [selected, top] = self.asked_lines;
        let same = target.and_then(|target| self.table.find(target));
        self.selected = same.unwrap_or_else(|| moved(self.selected, selected, lines[0]));
        // Whoever looks at the beginning wants to see what is new there.
        if self.top > 0 {
            self.top = moved(self.top, top, lines[1]);
        }
        self.clamp();
        if was_visible {
            self.scroll_to_selected();
        }
    }

    fn is_on_screen(&self, row: u64) -> bool {
        (self.top..self.top + self.lines()).contains(&row)
    }

    fn scroll_to_selected(&mut self) {
        self.top = self.top.clamp((self.selected + 1).saturating_sub(self.lines()), self.selected);
    }

    fn hear(&mut self, ui: &Ui, news: News) {
        match news {
            News::Answer(answer) => self.hear_answer(ui, answer),
            News::Icon(of, pixels, picture) => {
                self.icons.add(of, pixels, picture);
                ui.redraw();
            }
            News::Done(Done::NotOpened(name, why)) => {
                let text = format!("{}: {why}", shortened(&name));
                let is_soon = self.left_at.take().is_some_and(|at| at.elapsed() < STILL_HERE);
                if self.is_leaving {
                    self.is_leaving = false;
                    ui.set_timer(LEAVE, None);
                } else if !ui.is_visible() && is_soon {
                    // With everything that was in it.
                    self.hidden_at = Some(Instant::now());
                    self.show(ui);
                } else if !ui.is_visible() {
                    ui.notify("This could not be opened", &text);
                }
                self.complain(ui, &text);
                ui.redraw();
            }
            News::Done(Done::Failed(name, why)) => {
                let text = format!("{name}: {why}");
                self.complain(ui, &text);
                // The window is gone already.
                if !ui.is_visible() || self.is_leaving {
                    ui.notify("This did not work", &text);
                }
                ui.redraw();
            }
            News::Done(Done::Apps(apps)) => {
                if self.local.apps != apps {
                    self.local.apps = apps;
                    self.renew(ui);
                }
            }
            News::Done(Done::Missing(missing)) => {
                if self.local.missing != missing {
                    self.local.missing = missing;
                    self.renew(ui);
                }
            }
        }
    }

    /// Makes the list again after something other than the index has changed.
    fn renew(&mut self, ui: &Ui) {
        if self.page == Page::Search && self.is_answered() {
            self.is_refresh = true;
            self.mix();
            ui.redraw();
        }
    }

    fn hear_answer(&mut self, ui: &Ui, answer: Answer) {
        match answer {
            Answer::Connected => {
                if self.lost.take().is_some() {
                    self.link.ask(Ask::Status);
                    self.search(ui, true);
                }
            }
            Answer::Lost(why) => {
                self.lost = Some(why);
                self.drives.clear();
                self.table = Table { order: self.table.order, reverse: self.table.reverse, ..Table::default() };
                // That was meant for what the service would have found.
                self.pending = None;
                if !self.is_answered() {
                    self.answered = self.asked;
                    self.take(Found::default());
                    self.mix();
                }
                self.clamp();
            }
            Answer::Found(number, found) if number == self.asked && self.page == Page::Search => {
                self.took = self.asked_at.elapsed();
                self.answered = number;
                self.take(found);
                self.mix();
                if !self.is_refresh {
                    self.announce(ui);
                }
                self.run_pending(ui);
            }
            Answer::Listed { number, .. } if number == self.asked && self.page == Page::Table && !ui.is_visible() => {
                // It came too late. The next time the list is asked for again.
                self.answered = number;
                return self.link.ask(Ask::Forget);
            }
            Answer::Listed { number, list, offset, mut found, lines } if number == self.asked && self.page == Page::Table => {
                self.took = self.asked_at.elapsed();
                self.answered = number;
                let target = self.row(self.selected).map(|row| row.target);
                let mut items = std::mem::take(&mut found.items).into_iter().map(Some);
                let mut pages = HashMap::new();
                for page in offset / PAGE.. {
                    let some: Vec<_> = items.by_ref().take(PAGE as usize).collect();
                    // Also if the list is empty.
                    if some.is_empty() && !pages.is_empty() {
                        break;
                    }
                    pages.insert(page, some);
                }
                let (order, reverse, total) = (self.table.order, self.table.reverse, found.total + found.similar);
                self.table = Table { list: Some(list), total, pages, asked: HashSet::new(), order, reverse, made: Some(Instant::now()) };
                self.take(found);
                if self.is_refresh {
                    self.follow(target.as_ref(), lines);
                }
                self.clamp();
                if !self.is_refresh {
                    self.announce(ui);
                }
                self.run_pending(ui);
            }
            // These come too late, or say nothing.
            Answer::Found(..) | Answer::Listed { .. } | Answer::Done => return,
            Answer::Page { list, offset, items } => {
                if self.table.list != Some(list) {
                    return;
                }
                let page = offset / PAGE;
                self.table.asked.remove(&page);
                if self.table.pages.len() >= MOST_PAGES {
                    let here = self.top / PAGE;
                    self.table.pages.retain(|other, _| other.abs_diff(here) < MOST_PAGES as u64 / 3);
                }
                self.table.pages.insert(page, items);
                if self.is_silent {
                    self.announce(ui);
                }
                self.run_pending(ui);
            }
            Answer::Outdated(list) => {
                // If there is a newer question, its answer brings a new list anyway.
                if self.table.list == Some(list) && self.page == Page::Table && self.is_answered() {
                    self.search(ui, true);
                }
                return;
            }
            Answer::Status { changes, drives } => {
                let is_new = self.changes != changes;
                self.changes = changes;
                self.is_stale |= is_new;
                if is_new && self.page == Page::Drives {
                    self.ask_unreadable(&drives);
                }
                let is_different = self.drives != drives;
                self.drives = drives;
                if self.is_stale && self.may_refresh() {
                    self.search(ui, true);
                }
                if !is_different {
                    return;
                }
                self.clamp();
            }
            Answer::Unreadable(mount, all) => {
                let is_new = self.unreadable.get(&mount) != Some(&all);
                self.unreadable.insert(mount, all);
                self.clamp();
                if is_new && self.page == Page::Drives {
                    self.announce(ui);
                }
            }
        }
        ui.redraw();
    }

    /// Whether to show changes on the drives while the window is open.
    fn may_refresh(&self) -> bool {
        let is_time = match self.page {
            Page::Search => !self.is_blank(),
            Page::Table => self.table.made.is_some_and(|at| at.elapsed() > REFRESH_LIST),
            Page::Drives | Page::Options | Page::Help => false,
        };
        let is_calm = self.pressed.is_none() && self.moved.is_none_or(|at| at.elapsed() > CALM);
        is_time && is_calm && self.is_answered() && !self.is_leaving && self.measure.is_none()
    }

    fn ask_unreadable(&self, drives: &[Drive]) {
        drives.iter().filter(|drive| drive.unreadable > 0).for_each(|drive| self.link.ask(Ask::Unreadable(drive.mount.clone())));
    }

    fn forget_list(&mut self) {
        // It can take many megabytes in the service.
        if self.table.list.take().is_some() {
            self.link.ask(Ask::Forget);
        }
        self.table.total = 0;
        self.table.pages.clear();
        self.table.asked.clear();
    }

    fn tick(&mut self, ui: &Ui) {
        if self.message.as_ref().is_some_and(|message| message.at.elapsed() >= MESSAGE) {
            self.message = None;
            ui.redraw();
        }
        self.link.ask(Ask::Status);
    }

    /// Asks for the lines of a long list that are on the screen but not here yet.
    fn load_pages(&mut self) {
        let Some(list) = self.table.list.filter(|_| self.page == Page::Table) else { return };
        let last = (self.top + self.lines()).min(self.table.total.max(1) - 1);
        for page in self.top / PAGE..=last / PAGE {
            if !self.table.pages.contains_key(&page) && self.table.asked.insert(page) {
                // The ones before are dropped if there are too many, and have to be asked for again.
                if self.table.asked.len() > 4 {
                    self.table.asked = HashSet::from([page]);
                }
                self.link.ask(Ask::Page { list, offset: page * PAGE, limit: PAGE as u32 });
            }
        }
    }

    // Lines.

    /// Whether the last line offers the results that are not in the list.
    pub fn has_more(&self) -> bool {
        self.page == Page::Search && self.found.total + self.found.similar > self.found.items.len() as u64
    }

    /// How many lines there are.
    pub fn count(&self) -> u64 {
        match self.page {
            Page::Search | Page::Table if self.is_unfinished() => 0,
            Page::Search => self.rows.len() as u64 + u64::from(self.has_more()),
            Page::Table => self.table.total,
            Page::Drives => view::drive_lines(self).len() as u64,
            Page::Options => view::choices(self).len() as u64,
            Page::Help => 0,
        }
    }

    /// How many of them fit on the screen.
    pub fn lines(&self) -> u64 {
        match self.page {
            Page::Search if self.is_blank() => view::RECENT_ROWS,
            Page::Search | Page::Options | Page::Help => view::ROWS,
            Page::Table => view::TABLE_ROWS,
            Page::Drives => view::DRIVE_ROWS,
        }
    }

    fn clamp(&mut self) {
        self.selected = self.selected.min(self.count().saturating_sub(1));
        self.top = self.top.min(self.count().saturating_sub(self.lines()));
    }

    fn select(&mut self, ui: &Ui, row: u64) {
        if self.page == Page::Drives {
            self.scroll_to(ui, row);
            return self.announce(ui);
        }
        // Whoever moves on does not want what was asked for before.
        self.pending = None;
        self.asked_to_forget = None;
        self.moved = Some(Instant::now());
        self.selected = row;
        self.clamp();
        self.scroll_to_selected();
        self.paint(ui);
        self.announce(ui);
    }

    fn scroll_to(&mut self, ui: &Ui, top: u64) {
        let before = self.top;
        self.top = top;
        self.clamp();
        if self.top != before {
            ui.redraw();
        }
    }

    pub fn row(&self, at: u64) -> Option<Row> {
        match self.page {
            _ if self.is_unfinished => None,
            Page::Search => self.rows.get(at as usize).cloned(),
            Page::Table => self.table.pages.get(&(at / PAGE))?.get((at % PAGE) as usize)?.as_ref().map(Row::of_item),
            Page::Drives | Page::Options | Page::Help => None,
        }
    }

    // Keys.

    fn press_key(&mut self, ui: &Ui, key: Key, keys: Keys) {
        // While the menu of the icon is open, the keyboard belongs to this window although nobody sees it.
        if self.is_leaving || !ui.is_visible() {
            return;
        }
        let page = self.lines() - 1;
        // Nothing can be selected on the page with the drives, so there the keys scroll.
        let at = if self.page == Page::Drives { self.top } else { self.selected };
        match key {
            Key::Up => self.select(ui, at.saturating_sub(1)),
            Key::Down => self.select(ui, at + 1),
            Key::PageUp => self.select(ui, at.saturating_sub(page)),
            Key::PageDown => self.select(ui, at + page),
            Key::Home => self.select(ui, 0),
            Key::End => self.select(ui, u64::MAX - 1),
            Key::Enter if keys.alt => self.run(ui, Command::Properties),
            Key::Enter if keys.control && keys.shift => self.run(ui, Command::OpenAsAdmin),
            Key::Enter if keys.control => self.run(ui, Command::Reveal),
            Key::Enter => self.run(ui, Command::Open),
            Key::Escape if matches!(self.page, Page::Search | Page::Table) => self.hide(ui),
            Key::Back if self.page == Page::Search => {}
            Key::Escape | Key::Back => self.run(ui, Command::Go(Page::Search)),
            Key::Tab => self.run(ui, Command::ToggleTable),
            Key::Menu => self.run(ui, Command::RowMenu),
            Key::Function(1) => self.run(ui, Command::Go(Page::Help)),
            Key::Function(5) => {
                self.search(ui, true);
                self.link.ask(Ask::Status);
            }
            Key::Letter(digit @ '1'..='7') => self.run(ui, Command::Kind(digit as usize - '1' as usize)),
            Key::Letter('C') if keys.shift => self.run(ui, Command::CopyFile),
            Key::Letter('C') => self.run(ui, Command::Copy),
            Key::Letter('D') => self.run(ui, Command::Go(Page::Drives)),
            Key::Letter('F') => self.run(ui, Command::FilterMenu),
            Key::Letter('H') => self.run(ui, Command::ToggleHidden),
            Key::Letter('S') => self.run(ui, Command::SortMenu),
            Key::Letter(',') => self.run(ui, Command::Go(Page::Options)),
            Key::Letter(_) | Key::Function(_) => {}
        }
    }

    // Mouse.

    fn spot(&self, x: f32, y: f32) -> Option<Spot> {
        self.spots.iter().rev().find(|(place, _)| place.contains(x, y)).map(|(_, spot)| spot.clone())
    }

    fn set_hover(&mut self, ui: &Ui, spot: Option<Spot>) {
        if self.hover != spot {
            self.hover = spot;
            ui.redraw();
        }
    }

    fn move_mouse(&mut self, ui: &Ui, x: f32, y: f32) {
        // Windows also says this when a window appears below the mouse.
        if (x, y) == self.mouse_at {
            return;
        }
        self.mouse_at = (x, y);
        self.moved = Some(Instant::now());
        if let Some(Pressed { spot: Spot::Scrollbar, grip, .. }) = self.pressed {
            let top = view::scrolled_to(self, y - grip);
            self.scroll_to(ui, top);
        } else if !self.is_leaving {
            self.set_hover(ui, self.spot(x, y));
        }
    }

    fn press_mouse(&mut self, ui: &Ui, x: f32, y: f32, is_double: bool) {
        if self.is_leaving {
            return;
        }
        let Some(spot) = self.spot(x, y) else {
            self.last_press = None;
            return;
        };
        let target = match &spot {
            Spot::Row(row) | Spot::OnRow(row, _) => self.row(*row).map(|row| row.target),
            Spot::Do(_) | Spot::Scrollbar => None,
        };
        // The first click may have changed what is here, and nobody can have seen that yet.
        let this = Some((spot.clone(), target.clone()));
        let is_same = std::mem::replace(&mut self.last_press, this.clone()) == this;
        // Some people click everything twice. That should not take back what the first click did.
        let is_habit = matches!(spot, Spot::Do(Command::ToggleTable | Command::Go(_) | Command::ForgetAll));
        if is_double && (is_habit || !is_same) {
            return;
        }
        let mut grip = 0.0;
        match &spot {
            Spot::Scrollbar => {
                let (top, height) = view::thumb(self).unwrap_or_default();
                if (top..top + height).contains(&y) {
                    grip = y - top;
                } else {
                    grip = height / 2.0;
                    let top = view::scrolled_to(self, y - grip);
                    self.scroll_to(ui, top);
                }
            }
            // The list may have changed since it was drawn.
            Spot::Row(row) | Spot::OnRow(row, _) if *row >= self.count() => return,
            Spot::Row(row) | Spot::OnRow(row, _) => {
                self.selected = *row;
                self.pending = None;
                self.paint(ui);
            }
            Spot::Do(_) => {}
        }
        self.pressed = Some(Pressed { spot, is_double, target, grip });
    }

    /// Something happens only if the button is released where it was pressed.
    fn release_mouse(&mut self, ui: &Ui, at: Option<(f32, f32)>) {
        let Some(Pressed { spot, is_double, target, .. }) = self.pressed.take() else { return };
        let Some((x, y)) = at.filter(|(x, y)| self.spot(*x, *y).as_ref() == Some(&spot)) else { return };
        match spot {
            Spot::Scrollbar => {}
            Spot::Do(command) => self.run(ui, command),
            // The list has changed in the meantime.
            Spot::Row(row) | Spot::OnRow(row, _) if row != self.selected || self.row(row).map(|row| row.target) != target => {}
            Spot::OnRow(_, Command::RowMenu) => self.row_menu(ui, (x, y)),
            Spot::OnRow(_, command) => self.run_by_mouse(ui, command),
            // A table is used like the lists in Explorer, and everything else like the start menu.
            Spot::Row(_) if self.page == Page::Table && !is_double => {}
            // Nobody should do that by a click next to the button.
            Spot::Row(row) if self.page == Page::Options && view::is_serious(self, row) => {}
            Spot::Row(_) => self.run_by_mouse(ui, Command::Open),
        }
    }

    /// Does something with the line that was clicked. It is on the screen, whatever is on its way.
    fn run_by_mouse(&mut self, ui: &Ui, command: Command) {
        self.is_by_mouse = true;
        self.act(ui, command);
        self.is_by_mouse = false;
    }

    // Commands.

    /// Does something now, or when the line that it is about is there.
    pub fn run(&mut self, ui: &Ui, command: Command) {
        use Command::{Copy, CopyFile, Open, OpenAsAdmin, Properties, Reveal};
        let is_about_line = matches!(command, Open | OpenAsAdmin | Reveal | Copy | CopyFile | Properties);
        if is_about_line && self.is_line_missing() {
            self.pending = Some(command);
        } else {
            self.act(ui, command);
        }
    }

    /// Whether the selected line is still on its way.
    fn is_line_missing(&self) -> bool {
        match self.page {
            // What is on the screen belongs to the letters before.
            Page::Search | Page::Table if !self.is_answered() && !self.is_refresh => true,
            Page::Table => {
                let is_there = self.table.pages.contains_key(&(self.selected / PAGE));
                !is_there && (self.table.total > 0 || !self.is_answered())
            }
            _ => false,
        }
    }

    fn act(&mut self, ui: &Ui, command: Command) {
        use Command::*;
        match command {
            Open if self.page == Page::Options => {
                if let Some(choice) = view::choices(self).into_iter().nth(self.selected as usize) {
                    self.run(ui, choice.command);
                }
            }
            Open if self.has_more() && self.selected == self.rows.len() as u64 => self.run(ui, ShowAll),
            Open => self.open(ui, Verb::Open),
            OpenAsAdmin => self.open(ui, Verb::AsAdmin),
            Properties => self.open(ui, Verb::Properties),
            Reveal => self.reveal(ui),
            Copy => self.copy(ui),
            CopyFile => self.copy_file(ui),
            Forget => {
                if let Some(row) = self.row(self.selected) {
                    self.local.history.forget(&row.target);
                    self.save_history();
                    self.renew(ui);
                }
            }
            RowMenu => {
                self.scroll_to_selected();
                self.paint(ui);
                let y = view::row_top(self, self.selected.saturating_sub(self.top)) + 24.0;
                self.row_menu(ui, (120.0, y));
            }
            Kind(kind) => {
                self.kind = kind;
                if !matches!(self.page, Page::Search | Page::Table) {
                    self.page = Page::Search;
                }
                self.search(ui, false);
                self.paint(ui);
            }
            ToggleTable => self.go(ui, if self.page == Page::Table { Page::Search } else { Page::Table }),
            ShowAll => self.go(ui, Page::Table),
            SortBy(order) => {
                let is_same = self.table.order == order && self.page == Page::Table;
                self.table.reverse = is_same && !self.table.reverse;
                self.table.order = order;
                if self.page == Page::Table {
                    self.search(ui, false);
                    self.paint(ui);
                } else {
                    self.go(ui, Page::Table);
                }
            }
            SortMenu => self.sort_menu(ui),
            FilterMenu => self.filter_menu(ui),
            SetFilter(name, value) => {
                let text = filter::set(&self.text, name, &value);
                self.write_text(ui, &text);
            }
            RemoveFilters => {
                let text = filter::remove_all(&self.text);
                self.begin_with(ui, &text);
            }
            ToggleHidden => {
                self.options.show_hidden = !self.options.show_hidden;
                self.save_options();
                self.say(ui, if self.options.show_hidden { "Hidden files are shown" } else { "Hidden files are left out" });
                if self.page == Page::Search || self.page == Page::Table {
                    self.search(ui, false);
                }
                self.paint(ui);
            }
            Type(text) => self.begin_with(ui, text),
            Go(page) => self.go(ui, if self.page == page { Page::Search } else { page }),
            Shortcut => {
                // The old one would do what it always does.
                ui.set_hotkey(None);
                ui.record(true);
                self.is_recording = true;
                self.message = None;
                self.paint(ui);
            }
            Theme(theme) => {
                self.options.theme = theme;
                self.save_options();
                self.use_theme(ui);
                self.announce_choice(ui, &NextTheme);
            }
            NextTheme => {
                use crate::store::Theme::{Dark, Light, System};
                let next = match self.options.theme {
                    System => Light,
                    Light => Dark,
                    Dark => System,
                };
                self.run(ui, Theme(next));
            }
            ToggleStart => {
                self.options.start_with_windows = !self.options.start_with_windows;
                self.save_options();
                self.paint(ui);
                self.announce_choice(ui, &ToggleStart);
            }
            ToggleRemember => {
                self.options.remember = !self.options.remember;
                self.save_options();
                self.paint(ui);
                self.announce_choice(ui, &ToggleRemember);
            }
            // This cannot be undone.
            ForgetAll if !self.is_asked_to_forget() && !self.local.history.all.is_empty() => {
                self.asked_to_forget = Some(Instant::now());
                self.say(ui, "Do that again to forget everything you have opened");
                self.paint(ui);
            }
            ForgetAll => {
                self.asked_to_forget = None;
                self.local.history = History::default();
                self.save_history();
                self.renew(ui);
                self.say(ui, "Everything has been forgotten");
                self.paint(ui);
            }
            Website => {
                self.do_apart(ui, Task::Open { target: Target::Setting(WEBSITE.into()), name: "Website".into(), verb: Verb::Open });
                self.hide(ui);
                self.left_at = Some(Instant::now());
            }
            ShowWindow => self.show(ui),
            Quit => ui.quit(),
        }
    }

    /// Whether the next click on that button forgets everything.
    pub fn is_asked_to_forget(&self) -> bool {
        self.asked_to_forget.is_some_and(|at| at.elapsed() < MESSAGE)
    }

    /// Searches for this and nothing else.
    fn begin_with(&mut self, ui: &Ui, text: &str) {
        self.kind = 0;
        if text != self.text {
            return self.write_text(ui, text);
        }
        if self.page != Page::Table {
            self.page = Page::Search;
        }
        self.search(ui, false);
        ui.redraw();
    }

    fn run_pending(&mut self, ui: &Ui) {
        if let Some(command) = self.pending.take() {
            self.run(ui, command);
        }
    }

    fn go(&mut self, ui: &Ui, page: Page) {
        self.forget_list();
        self.stop_recording(ui);
        self.page = page;
        match page {
            Page::Drives => self.ask_unreadable(&self.drives),
            Page::Table => self.take(Found::default()),
            _ => {}
        }
        self.search(ui, false);
        self.paint(ui);
        if self.is_answered() {
            self.announce(ui);
        }
    }

    fn stop_recording(&mut self, ui: &Ui) {
        if std::mem::take(&mut self.is_recording) {
            ui.record(false);
            ui.set_hotkey(self.hotkey);
        }
    }

    fn do_apart(&mut self, ui: &Ui, task: Task) {
        let tell = teller(ui, &self.tell);
        if do_apart(task, self.shell.clone(), move |done| tell(News::Done(done))).is_err() {
            self.complain(ui, "Windows gives RustySeek no thread to open this");
        }
    }

    fn open(&mut self, ui: &Ui, verb: Verb) {
        let Some(row) = self.row(self.selected) else { return };
        match verb {
            Verb::AsAdmin if !can_be_admin(&row) => {
                self.complain(ui, "Only programs can run as administrator");
                return ui.redraw();
            }
            Verb::Properties if !matches!(row.target, Target::File(_)) => {
                self.complain(ui, "Only files and folders have properties");
                return ui.redraw();
            }
            Verb::Properties => {}
            Verb::Open | Verb::AsAdmin => self.remember(&row),
        }
        self.leave(ui, &format!("Opening {}", row.name));
        self.do_apart(ui, Task::Open { target: row.target, name: row.name, verb });
    }

    fn reveal(&mut self, ui: &Ui) {
        let Some(row) = self.row(self.selected) else { return };
        let Target::File(path) = &row.target else {
            self.complain(ui, "This is not in a folder");
            return ui.redraw();
        };
        let task = Task::Reveal { path: path.clone(), name: row.name.clone() };
        self.remember(&row);
        self.leave(ui, &format!("Opening the folder of {}", row.name));
        self.do_apart(ui, task);
    }

    /// Hides the window after its work is done, and begins with an empty one the next time.
    fn leave(&mut self, ui: &Ui, message: &str) {
        self.is_leaving = true;
        self.left_at = Some(Instant::now());
        if self.is_by_mouse {
            self.say(ui, message);
            self.paint(ui);
            ui.set_timer(LEAVE, Some(LINGER));
        } else {
            self.hide(ui);
        }
    }

    fn copy(&mut self, ui: &Ui) {
        let Some(row) = self.row(self.selected) else { return };
        let (units, what) = match &row.target {
            Target::File(path) => (name::to_utf16(path), "Path"),
            Target::App(_) | Target::Setting(_) => (row.name.encode_utf16().collect(), "Name"),
        };
        match ui.copy(&units) {
            Ok(()) => self.say(ui, &format!("{what} copied")),
            Err(_) => self.complain(ui, "Another program is using the clipboard. Try again."),
        }
        ui.redraw();
    }

    fn copy_file(&mut self, ui: &Ui) {
        let Some(row) = self.row(self.selected) else { return };
        match &row.target {
            Target::File(path) => match ui.copy_file(&name::to_utf16(path)) {
                Ok(()) => self.say(ui, "File copied. Paste it into a folder or a message."),
                Err(_) => self.complain(ui, "Another program is using the clipboard. Try again."),
            },
            Target::App(_) | Target::Setting(_) => self.complain(ui, "Only files and folders can be copied"),
        }
        ui.redraw();
    }

    /// Lets a screen reader say what is selected, or what is on the page.
    fn announce(&mut self, ui: &Ui) {
        let text = view::spoken(self);
        self.is_silent = text.is_none() && self.page == Page::Table;
        if let Some(text) = text {
            ui.announce(&text);
        }
    }

    /// Lets a screen reader say how an option is now.
    fn announce_choice(&self, ui: &Ui, command: &Command) {
        if let Some(choice) = view::choices(self).iter().find(|choice| choice.command == *command) {
            ui.announce(&choice.spoken());
        }
    }

    fn remember(&mut self, row: &Row) {
        if self.options.remember {
            self.local.history.add(row.target.clone(), &row.name, row.is_folder, now());
            self.save_history();
        }
    }

    fn save_history(&self) {
        if let Some(folder) = &self.folder {
            self.keeper.give(Task::SaveHistory(folder.clone(), self.local.history.clone()));
        }
    }

    fn save_options(&self) {
        if let Some(folder) = &self.folder {
            self.keeper.give(Task::SaveOptions(folder.clone(), self.options.clone()));
        }
    }

    // Menus.

    /// Shows a menu and does what was chosen.
    fn choose(&mut self, ui: &Ui, at: Option<(f32, f32)>, fill: impl FnOnce(&Self, &mut Entries) -> Vec<MenuItem>) {
        let mut entries = Entries::default();
        let items = fill(self, &mut entries);
        let chosen = ui.menu(&items, at).and_then(|id| entries.0.get((id as usize).checked_sub(1)?).cloned());
        // If it is about a line, that one is on the screen.
        if let Some(command) = chosen {
            self.act(ui, command);
        }
    }

    fn row_menu(&mut self, ui: &Ui, at: (f32, f32)) {
        let Some(row) = self.row(self.selected) else { return };
        self.choose(ui, Some(at), |_, entries| {
            let is_file = matches!(row.target, Target::File(_));
            let mut items = vec![entries.add("Open\tEnter", Command::Open)];
            if is_file {
                items.push(entries.add("Show in folder\tCtrl+Enter", Command::Reveal));
            }
            if can_be_admin(&row) {
                items.push(entries.add("Run as administrator\tCtrl+Shift+Enter", Command::OpenAsAdmin));
            }
            items.push(MenuItem::Line);
            items.push(entries.add(if is_file { "Copy path\tCtrl+C" } else { "Copy name\tCtrl+C" }, Command::Copy));
            if is_file {
                items.push(entries.add("Copy file\tCtrl+Shift+C", Command::CopyFile));
                items.push(entries.add("Properties\tAlt+Enter", Command::Properties));
            }
            if row.is_known {
                items.push(MenuItem::Line);
                items.push(entries.add("Forget that I opened this", Command::Forget));
            }
            items
        });
    }

    fn filter_menu(&mut self, ui: &Ui) {
        const TIMES: [(&str, &str); 7] = [
            ("Today", "today"),
            ("Yesterday", "yesterday"),
            ("This week", "thisweek"),
            ("Last week", "lastweek"),
            ("This month", "thismonth"),
            ("This year", "thisyear"),
            ("Last year", "lastyear"),
        ];
        const SIZES: [(&str, &str); 6] = [
            ("Over 1 MB", ">1mb"),
            ("Over 10 MB", ">10mb"),
            ("Over 100 MB", ">100mb"),
            ("Over 1 GB", ">1gb"),
            ("Under 100 KB", "<100kb"),
            ("Empty", "0"),
        ];
        self.choose(ui, Some(view::FILTER_MENU), |app, entries| {
            let mut sub = |title: &str, name: &'static str, values: &[(String, String)]| {
                let current = filter::value(&app.text, name);
                let one = |(text, value): &(String, String)| {
                    let is_on = current.is_some_and(|current| current.eq_ignore_ascii_case(value));
                    entries.add(text, Command::SetFilter(name, value.clone())).checked(is_on)
                };
                MenuItem::menu(title, values.iter().map(one).collect())
            };
            let own = |all: &[(&str, &str)]| -> Vec<(String, String)> {
                all.iter().map(|(text, value)| ((*text).into(), (*value).into())).collect()
            };
            let letter = |drive: &Drive| drive.mount.trim_end_matches(['\\', ':']).to_string();
            let drives: Vec<(String, String)> =
                app.drives.iter().filter(|drive| letter(drive).len() == 1).map(|drive| (view::drive_name(drive), letter(drive))).collect();
            let mut items = vec![sub("Changed", "modified", &own(&TIMES)), sub("Size", "size", &own(&SIZES))];
            if !drives.is_empty() {
                items.push(sub("Drive", "disk", &drives));
            }
            let is_any = filter::is_any(&app.text) || app.kind != 0;
            items.extend([
                MenuItem::Line,
                entries.add("Hidden and system files\tCtrl+H", Command::ToggleHidden).checked(app.options.show_hidden),
            ]);
            items.push(entries.add("Remove all filters", Command::RemoveFilters).enabled(is_any));
            items
        });
    }

    fn sort_menu(&mut self, ui: &Ui) {
        const ORDERS: [(&str, Order); 4] =
            [("Name", Order::Name), ("Drive, then name", Order::Disk), ("Size", Order::Size), ("Date changed", Order::Date)];
        self.choose(ui, Some((view::WIDTH / 2.0, view::LIST)), |app, entries| {
            let is_table = app.page == Page::Table;
            let one =
                |(name, order): &(&str, Order)| entries.add(name, Command::SortBy(*order)).checked(is_table && app.table.order == *order);
            let mut items: Vec<MenuItem> = ORDERS.iter().map(one).collect();
            if is_table {
                items.extend([MenuItem::Line, entries.add("Best results first\tTab", Command::Go(Page::Search))]);
            }
            items
        });
    }

    fn tray_menu(&mut self, ui: &Ui) {
        self.choose(ui, None, |app, entries| {
            let open = app.hotkey.map_or("Open RustySeek".into(), |key| format!("Open RustySeek\t{}", key.name()));
            vec![
                entries.add(&open, Command::ShowWindow),
                MenuItem::Line,
                entries.add("Options", Command::Go(Page::Options)),
                entries.add("Drives", Command::Go(Page::Drives)),
                MenuItem::Line,
                entries.add("Quit", Command::Quit),
            ]
        });
        // Choosing a page opens the window too.
        if !matches!(self.page, Page::Search | Page::Table) && !ui.is_visible() {
            self.hidden_at = Some(Instant::now());
            self.show(ui);
        }
    }

    // Texts about the state.

    /// How far the drives are, if not all are done.
    pub fn progress(&self) -> Option<String> {
        let is_open = |drive: &&Drive| !matches!(drive.state, State::Current | State::Trouble(_));
        let drive = self.drives.iter().find(is_open)?;
        let letter = drive.mount.trim_end_matches('\\');
        Some(match drive.state {
            State::Scanning(Some(percent)) => format!("Reading {letter} {percent}%"),
            State::Scanning(None) => format!("Reading {letter} {} found so far", count(drive.entries)),
            State::CatchingUp => format!("Checking what has changed on {letter}"),
            _ => format!("Opening {letter}"),
        })
    }

    fn measure_step(&mut self, ui: &Ui) {
        let Some(measure) = &mut self.measure else { return };
        ui.set_timer(STEP, None);
        match measure.step(ui, self.drives.iter().map(|drive| drive.entries).sum()) {
            Some(pause) => ui.set_timer(STEP, Some(pause)),
            None => ui.quit(),
        }
    }
}

/// A name that leaves room for what is said about it.
fn shortened(name: &str) -> String {
    let letters: Vec<char> = name.chars().collect();
    if letters.len() <= 44 {
        return name.into();
    }
    let part = |range: &[char]| range.iter().collect::<String>();
    format!("{}\u{2026}{}", part(&letters[..28]), part(&letters[letters.len() - 14..]))
}

/// Gives each entry of a menu a number, and knows what it does.
#[derive(Default)]
struct Entries(Vec<Command>);

impl Entries {
    fn add(&mut self, text: &str, command: Command) -> MenuItem {
        self.0.push(command);
        MenuItem::new(self.0.len() as u32, text)
    }
}

fn can_be_admin(row: &Row) -> bool {
    match &row.target {
        Target::App(_) => true,
        Target::Setting(_) => false,
        Target::File(path) => {
            let path = path.to_ascii_lowercase();
            [&b".exe"[..], b".lnk", b".bat", b".cmd", b".msc", b".msi"].iter().any(|end| path.ends_with(end)) && !row.is_folder
        }
    }
}
