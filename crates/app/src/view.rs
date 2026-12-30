//! Draws the window. Whatever can be clicked is written down in [`App::spots`] while it is drawn.

use rustyseek_core::loose::marks;
use rustyseek_gui::{Align, Canvas, Color, Font, Rect, Shorten};
use rustyseek_wire::{Drive, Order, State};

use crate::app::{App, Command, KINDS, Page, now};
use crate::filter;
use crate::rows::Row;
use crate::store::{Target, Theme};
use crate::text::{count, date, full_date, harmless, size};
use crate::workers::{Icon, icon_of};

pub const WIDTH: f32 = 840.0;
pub const HEIGHT: f32 = 600.0;
/// The text box.
pub const TEXT: Rect = Rect::new(58.0, 17.0, 680.0, 30.0);
pub const TEXT_SIZE: f32 = 20.0;

const CHIPS: f32 = 62.0;
const CHIP_HEIGHT: f32 = 28.0;
/// Where the list begins and how high it is.
pub const LIST: f32 = 104.0;
const LIST_HEIGHT: f32 = 450.0;
const ROW: f32 = 50.0;
/// The title above the things opened before.
const HEADING: f32 = 30.0;
const HEADER: f32 = 30.0;
const TABLE_ROW: f32 = 28.0;
const DRIVE_ROW: f32 = 28.0;
pub const ROWS: u64 = (LIST_HEIGHT / ROW) as u64;
pub const RECENT_ROWS: u64 = ((LIST_HEIGHT - HEADING) / ROW) as u64;
pub const TABLE_ROWS: u64 = ((LIST_HEIGHT - HEADER) / TABLE_ROW) as u64;
pub const DRIVE_ROWS: u64 = (LIST_HEIGHT / DRIVE_ROW) as u64;
const SCROLLBAR: Rect = Rect::new(WIDTH - 14.0, LIST, 14.0, LIST_HEIGHT);
const STATUS: f32 = 38.0;
/// Where the menu with the filters opens.
pub const FILTER_MENU: (f32, f32) = (WIDTH - 200.0, CHIPS + CHIP_HEIGHT + 4.0);

/// Something that can be clicked.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Spot {
    Row(u64),
    /// A button on a line, which is about that line.
    OnRow(u64, Command),
    Do(Command),
    Scrollbar,
}

#[derive(Clone, Copy, Debug)]
pub struct Colors {
    pub background: Color,
    pub text: Color,
    pub muted: Color,
    pub accent: Color,
    pub line: Color,
    hover: Color,
    selected: Color,
    /// Text on the selected line.
    on_selected: Option<Color>,
    chip: Color,
    /// On a filled button.
    on_accent: Color,
    /// A button under the mouse, and what is on it.
    hot: Color,
    on_hot: Color,
    warning: Color,
}

impl Colors {
    /// Whether the user needs a strong contrast. Then every surface has the colour of the background, so buttons
    /// need a border.
    fn is_strong(&self) -> bool {
        self.on_selected.is_some()
    }

    /// For what is on the selected line.
    fn on_selection(self) -> Self {
        let Some(on_selected) = self.on_selected else { return self };
        let [text, muted, accent, line, warning] = [on_selected; 5];
        let (chip, on_accent, hot, on_hot) = (self.selected, self.selected, self.background, self.text);
        Self { text, muted, accent, line, warning, chip, on_accent, hot, on_hot, ..self }
    }
}

pub fn colors(is_dark: bool) -> Colors {
    if let Some(contrast) = rustyseek_gui::contrast() {
        let [background, text, selected, on_selected] =
            [contrast.background, contrast.text, contrast.selected, contrast.on_selected].map(Color::solid);
        return Colors {
            background,
            text,
            // Grey is only for what cannot be used there.
            muted: text,
            accent: Color::solid(contrast.accent),
            line: text,
            hover: background,
            selected,
            on_selected: Some(on_selected),
            chip: background,
            on_accent: background,
            hot: selected,
            on_hot: on_selected,
            warning: text,
        };
    }
    let [background, text, muted, accent, line, hover, selected, chip, on_accent, warning] = if is_dark {
        [0x111217, 0xECEEF2, 0x9AA0AC, 0x3BE092, 0x272A34, 0x1A1C23, 0x1C2B27, 0x1E2028, 0x07130D, 0xF2B84B]
    } else {
        [0xFFFFFF, 0x16181D, 0x5F6673, 0x0A7F49, 0xE3E6EA, 0xF3F5F7, 0xDFF4E8, 0xF0F2F5, 0xFFFFFF, 0x8F5200]
    }
    .map(Color::solid);
    let (hot, on_hot) = (line, text);
    Colors { background, text, muted, accent, line, hover, selected, on_selected: None, chip, on_accent, hot, on_hot, warning }
}

const NAME: Font = Font::new(14.5, 400);
const SMALL: Font = Font::new(12.0, 400);
const SMALL_RIGHT: Font = SMALL.align(Align::Right);
const PATH: Font = SMALL.shorten(Shorten::Path);
const CELL: Font = Font::new(13.0, 400);
const TITLE: Font = Font::new(14.5, 600);

/// Symbols of the font that Windows uses in its own programs.
mod symbol {
    pub const OPTIONS: &str = "\u{E713}";
    pub const HELP: &str = "\u{E897}";
    pub const FILTER: &str = "\u{E71C}";
    pub const TABLE: &str = "\u{E8FD}";
    pub const BACK: &str = "\u{E72B}";
    pub const FOLDER: &str = "\u{E838}";
    pub const COPY: &str = "\u{E8C8}";
    pub const MORE: &str = "\u{E712}";
    pub const FILE: &str = "\u{E8A5}";
    pub const APP: &str = "\u{ECAA}";
}

pub fn draw(app: &mut App, canvas: &mut Canvas, scale: f32) {
    let colors = colors(app.is_dark());
    app.spots.clear();
    canvas.clear(colors.background);
    draw_top(app, canvas, colors);
    match app.page {
        Page::Search if app.count() == 0 || app.is_unfinished() => draw_nothing(app, canvas, colors),
        Page::Search => draw_rows(app, canvas, colors, scale),
        Page::Table => draw_table(app, canvas, colors, scale),
        Page::Drives => draw_drives(app, canvas, colors),
        Page::Options => draw_options(app, canvas, colors),
        Page::Help => draw_help(app, canvas, colors),
    }
    draw_scrollbar(app, canvas, colors);
    draw_status(app, canvas, colors);
}

/// The magnifier of RustySeek.
fn draw_logo(canvas: &mut Canvas, x: f32, y: f32, size: f32, colors: Colors) {
    let thick = size * 0.13;
    canvas.outline(Rect::new(x, y, size * 0.74, size * 0.74), size * 0.37, thick, colors.text);
    canvas.line((x + size * 0.66, y + size * 0.66), (x + size * 0.95, y + size * 0.95), thick * 1.1, colors.accent);
}

fn draw_button(app: &mut App, canvas: &mut Canvas, place: Rect, text: &str, spot: Spot, is_on: bool, colors: Colors) {
    let is_hot = app.hover.as_ref() == Some(&spot);
    if is_on || is_hot {
        canvas.fill(place, 7.0, colors.hot);
    }
    let color = match (is_on, is_hot) {
        (true, _) if !colors.is_strong() => colors.accent,
        (false, false) => colors.muted,
        _ => colors.on_hot,
    };
    canvas.text(text, place, Font::symbols(15.0), color);
    app.spots.push((place, spot));
}

/// A rounded button with text, as wide as it has to be. `x` is its left or its right side.
struct Chip<'a> {
    text: &'a str,
    symbol: Option<&'a str>,
    is_on: bool,
    is_right: bool,
}

fn draw_chip(app: &mut App, canvas: &mut Canvas, x: f32, y: f32, chip: Chip, command: Command, colors: Colors) -> f32 {
    // As wide as in bold, so that nothing moves.
    let text_width = canvas.measure(chip.text, Font::new(12.5, 600)).ceil();
    let symbol_width = if chip.symbol.is_some() { 20.0 } else { 0.0 };
    let width = text_width + symbol_width + 24.0;
    let place = Rect::new(if chip.is_right { x - width } else { x }, y, width, CHIP_HEIGHT);
    let spot = Spot::Do(command);
    let (fill, color) = match (chip.is_on, app.hover.as_ref() == Some(&spot)) {
        (true, _) => (colors.accent, colors.on_accent),
        (false, true) => (colors.hot, colors.on_hot),
        (false, false) => (colors.chip, colors.muted),
    };
    canvas.fill(place, CHIP_HEIGHT / 2.0, fill);
    if colors.is_strong() {
        canvas.outline(place, CHIP_HEIGHT / 2.0, 1.0, colors.line);
    }
    if let Some(symbol) = chip.symbol {
        canvas.text(symbol, Rect::new(place.x + 10.0, y, 16.0, CHIP_HEIGHT), Font::symbols(12.0), color);
    }
    let font = Font::new(12.5, if chip.is_on { 600 } else { 400 }).align(Align::Center);
    canvas.text(chip.text, Rect::new(place.x + symbol_width, y, width - symbol_width, CHIP_HEIGHT), font, color);
    app.spots.push((place, spot));
    width
}

fn draw_top(app: &mut App, canvas: &mut Canvas, colors: Colors) {
    draw_logo(canvas, 23.0, 21.5, 21.0, colors);
    let button = |i: f32| Rect::new(WIDTH - 14.0 - 34.0 * (i + 1.0) - 4.0 * i, 15.0, 34.0, 34.0);
    let is_page = app.page;
    draw_button(app, canvas, button(1.0), symbol::HELP, Spot::Do(Command::Go(Page::Help)), is_page == Page::Help, colors);
    draw_button(app, canvas, button(0.0), symbol::OPTIONS, Spot::Do(Command::Go(Page::Options)), is_page == Page::Options, colors);

    let title = match app.page {
        Page::Search | Page::Table => None,
        Page::Drives => Some("Drives"),
        Page::Options => Some("Options"),
        Page::Help => Some("Help"),
    };
    if let Some(title) = title {
        let back = Rect::new(16.0, CHIPS - 2.0, 32.0, 32.0);
        draw_button(app, canvas, back, symbol::BACK, Spot::Do(Command::Go(app.page)), false, colors);
        canvas.text(title, Rect::new(56.0, CHIPS, 400.0, CHIP_HEIGHT), Font::new(16.0, 600), colors.text);
    } else {
        let mut x = 16.0;
        for (i, (name, _)) in KINDS.iter().enumerate() {
            let chip = Chip { text: name, symbol: None, is_on: app.kind == i, is_right: false };
            x += draw_chip(app, canvas, x, CHIPS, chip, Command::Kind(i), colors) + 6.0;
        }
        let right = WIDTH - 16.0;
        let table = Chip { text: "Browse all", symbol: Some(symbol::TABLE), is_on: app.page == Page::Table, is_right: true };
        let width = draw_chip(app, canvas, right, CHIPS, table, Command::ToggleTable, colors);
        let filter = Chip { text: "Filter", symbol: Some(symbol::FILTER), is_on: filter::is_any(&app.text), is_right: true };
        draw_chip(app, canvas, right - width - 6.0, CHIPS, filter, Command::FilterMenu, colors);
    }
    canvas.line((0.0, LIST - 5.5), (WIDTH, LIST - 5.5), 1.0, colors.line);
}

/// Where a line begins.
pub fn row_top(app: &App, line: u64) -> f32 {
    let line = line as f32;
    match app.page {
        Page::Search if app.is_blank() => LIST + HEADING + ROW * line,
        Page::Search | Page::Options | Page::Help => LIST + ROW * line,
        Page::Table => LIST + HEADER + TABLE_ROW * line,
        Page::Drives => LIST + DRIVE_ROW * line,
    }
}

/// `place` is a square.
fn draw_icon(app: &mut App, canvas: &mut Canvas, row: &Row, place: Rect, scale: f32, colors: Colors) {
    let pixels = (place.width * scale).round() as u32;
    match app.icons.get(icon_of(&row.target, row.is_folder), pixels) {
        Icon::Picture(number, picture) => {
            // Between two pixels it would be blurred.
            let whole = |at: f32| (at * scale).round() / scale;
            let length = pixels as f32 / scale;
            canvas.picture(number, picture, Rect::new(whole(place.x), whole(place.y), length, length));
        }
        Icon::Missing => {
            let symbol = match &row.target {
                Target::App(_) => symbol::APP,
                Target::Setting(_) => symbol::OPTIONS,
                Target::File(_) if row.is_folder => symbol::FOLDER,
                Target::File(_) => symbol::FILE,
            };
            canvas.text(symbol, place, Font::symbols(place.width * 0.7), colors.muted);
        }
        Icon::Loading => {}
    }
}

/// Shows that the mouse is over something.
fn draw_hover(canvas: &mut Canvas, place: Rect, radius: f32, colors: Colors) {
    canvas.fill(place, radius, colors.hover);
    if colors.is_strong() {
        canvas.outline(place, radius, 1.0, colors.selected);
    }
}

/// The background of a line, and that it can be clicked. Returns the colours for what is on it.
fn draw_line(app: &mut App, canvas: &mut Canvas, colors: Colors, at: u64, place: Rect) -> Colors {
    let spot = Spot::Row(at);
    let is_hovered = matches!(&app.hover, Some(Spot::Row(row) | Spot::OnRow(row, _)) if *row == at);
    app.spots.push((place, spot));
    if at == app.selected {
        canvas.fill(place, 8.0, colors.selected);
        if !colors.is_strong() {
            let height = (place.height * 0.44).round();
            canvas.fill(Rect::new(place.x, place.y + (place.height - height) / 2.0, 3.0, height), 1.5, colors.accent);
        }
        return colors.on_selection();
    }
    if is_hovered {
        draw_hover(canvas, place, 8.0, colors);
    }
    colors
}

fn draw_name(app: &App, canvas: &mut Canvas, colors: Colors, row: &Row, place: Rect, font: Font) {
    let name = harmless(&row.name);
    let color = if row.is_hidden { colors.muted } else { colors.text };
    // The type says a lot about a file, so it stays if the name is too long.
    let is_type = |end: &str| (1..=8).contains(&end.len()) && !end.contains(' ');
    let has_type = !row.is_folder && name.rsplit_once('.').is_some_and(|(_, end)| is_type(end));
    let font = if has_type { font.shorten(Shorten::Name) } else { font };
    canvas.marked_text(&name, &marks(&app.query, &name), place, font, color, colors.accent);
}

/// The line after the best results.
fn show_all(app: &App) -> String {
    format!("Show all {} results", count(app.found.total + app.found.similar))
}

fn draw_rows(app: &mut App, canvas: &mut Canvas, colors: Colors, scale: f32) {
    /// For date and size.
    const RIGHT: f32 = 116.0;
    if app.is_blank() {
        canvas.text("Opened before", Rect::new(24.0, LIST, 400.0, HEADING), Font::new(12.0, 600), colors.muted);
    }
    for at in app.top..(app.top + app.lines()).min(app.count()) {
        let y = row_top(app, at - app.top);
        let place = Rect::new(8.0, y + 1.0, WIDTH - 24.0, ROW - 2.0);
        let colors = draw_line(app, canvas, colors, at, place);
        let Some(row) = app.row(at) else {
            let text = show_all(app);
            canvas.text(symbol::TABLE, Rect::new(22.0, y + 9.0, 32.0, 32.0), Font::symbols(18.0), colors.accent);
            canvas.text(&text, Rect::new(66.0, y, 400.0, ROW), NAME, colors.text);
            canvas.text("In a table that can be sorted", Rect::new(WIDTH - 324.0, y, 296.0, ROW), SMALL_RIGHT, colors.muted);
            continue;
        };
        draw_icon(app, canvas, &row, Rect::new(22.0, y + 9.0, 32.0, 32.0), scale, colors);
        let mut right = WIDTH - 28.0 - RIGHT;
        let modified = date(row.modified, now(), &app.zone, app.uses_24_hours);
        canvas.text(&modified, Rect::new(right, y + 7.0, RIGHT, 18.0), SMALL_RIGHT, colors.muted);
        let extent = match row.size {
            Some(bytes) => size(bytes),
            None if row.modified > 0 && row.is_folder => "Folder".into(),
            None => String::new(),
        };
        canvas.text(&extent, Rect::new(right, y + 25.0, RIGHT, 18.0), SMALL_RIGHT, colors.muted);
        if modified.is_empty() && extent.is_empty() {
            right = WIDTH - 28.0;
        }
        // Buttons only where the user is.
        let is_hovered = matches!(&app.hover, Some(Spot::Row(row) | Spot::OnRow(row, _)) if *row == at);
        if is_hovered || at == app.selected {
            let mut buttons = vec![(symbol::MORE, Command::RowMenu)];
            if matches!(row.target, Target::File(_)) {
                buttons.extend([(symbol::COPY, Command::Copy), (symbol::FOLDER, Command::Reveal)]);
            }
            for (symbol, command) in buttons {
                right -= 34.0;
                draw_button(app, canvas, Rect::new(right, y + 9.0, 32.0, 32.0), symbol, Spot::OnRow(at, command), false, colors);
            }
            right -= 4.0;
        }
        let width = right - 66.0 - 8.0;
        draw_name(app, canvas, colors, &row, Rect::new(66.0, y + 5.0, width, 21.0), NAME);
        canvas.text(&harmless(&row.place), Rect::new(66.0, y + 26.0, width, 17.0), PATH, colors.muted);
    }
}

/// Position, width, title, and what a click sorts by.
const COLUMNS: [(f32, f32, &str, Order); 4] = [
    (46.0, 338.0, "Name", Order::Name),
    (396.0, 200.0, "Location", Order::Disk),
    (604.0, 76.0, "Size", Order::Size),
    (694.0, 126.0, "Changed", Order::Date),
];

fn draw_table(app: &mut App, canvas: &mut Canvas, colors: Colors, scale: f32) {
    for (i, (x, width, title, order)) in COLUMNS.into_iter().enumerate() {
        let place = Rect::new(x, LIST, width, HEADER - 4.0);
        let spot = Spot::Do(Command::SortBy(order));
        let is_on = app.table.order == order;
        let color = if is_on || app.hover.as_ref() == Some(&spot) { colors.text } else { colors.muted };
        // Names begin with A, but sizes and dates with the largest.
        let is_up = app.table.reverse != matches!(order, Order::Name | Order::Disk);
        let arrow = match (is_on, is_up) {
            (false, _) => "",
            (true, true) => " \u{2191}",
            (true, false) => " \u{2193}",
        };
        let font = Font::new(12.0, if is_on { 600 } else { 400 }).align(if i == 2 { Align::Right } else { Align::Left });
        canvas.text(&format!("{title}{arrow}"), place, font, color);
        app.spots.push((place, spot));
    }
    canvas.line((16.0, LIST + HEADER - 3.5), (WIDTH - 20.0, LIST + HEADER - 3.5), 1.0, colors.line);
    if app.lost.is_some() || app.is_unfinished() || (app.table.list.is_some() && app.table.total == 0) {
        return draw_nothing(app, canvas, colors);
    }
    for at in app.top..(app.top + TABLE_ROWS).min(app.count()) {
        let y = row_top(app, at - app.top);
        let colors = draw_line(app, canvas, colors, at, Rect::new(8.0, y, WIDTH - 24.0, TABLE_ROW));
        // It is on its way, or has been deleted.
        let Some(row) = app.row(at) else { continue };
        draw_icon(app, canvas, &row, Rect::new(21.0, y + 6.0, 16.0, 16.0), scale, colors);
        let cell = |i: usize| Rect::new(COLUMNS[i].0, y, COLUMNS[i].1, TABLE_ROW);
        draw_name(app, canvas, colors, &row, cell(0), CELL);
        canvas.text(&harmless(&row.place), cell(1), PATH, colors.muted);
        canvas.text(&row.size.map_or(String::new(), size), cell(2), SMALL_RIGHT, colors.muted);
        canvas.text(&full_date(row.modified, &app.zone, app.uses_24_hours), cell(3), SMALL, colors.muted);
    }
}

/// Words that show what can be typed.
const EXAMPLES: [(&str, &str); 8] = [
    ("annual report", "Names with both words, in any order. Typing mistakes are fine."),
    ("ext:pdf", "Only this type of file. Several: ext:pdf,docx"),
    ("modified:today", "Also yesterday, thisweek, lastmonth, 7d, 2025, 2025-03"),
    ("size:>100mb", "Also size:<10kb, or size:1mb..5mb"),
    ("disk:D", "Only on this drive"),
    ("*.jp?g", "* stands for any text, ? for one character"),
    (r"docs\rep", "Names that begin with rep, in a folder that ends with docs"),
    ("!draft", "Without this word. Also !ext:tmp or !kind:folder"),
];

/// Lines with examples that can be clicked. Returns where the next thing can be.
fn draw_examples(app: &mut App, canvas: &mut Canvas, colors: Colors, y: f32, most: usize) -> f32 {
    const HEIGHT: f32 = 30.0;
    for (i, (example, meaning)) in EXAMPLES.into_iter().take(most).enumerate() {
        let place = Rect::new(16.0, y + HEIGHT * i as f32, 484.0, HEIGHT);
        let spot = Spot::Do(Command::Type(example));
        if app.hover.as_ref() == Some(&spot) {
            draw_hover(canvas, place, 7.0, colors);
        }
        canvas.text(example, Rect::new(28.0, place.y, 118.0, HEIGHT), Font::new(13.0, 600), colors.accent);
        canvas.text(meaning, Rect::new(150.0, place.y, 346.0, HEIGHT), SMALL, colors.muted);
        app.spots.push((place, spot));
    }
    y + HEIGHT * EXAMPLES.len().min(most) as f32
}

/// The keys in `Ctrl+Shift+C`. The last one can be the plus key itself.
fn single_keys(keys: &str) -> impl Iterator<Item = &str> {
    let (held, last) = match keys.strip_suffix('+') {
        Some(held) => (held, "+"),
        None => keys.rsplit_once('+').unwrap_or(("", keys)),
    };
    held.split('+').filter(|key| !key.is_empty()).chain([last])
}

/// Draws keys as on a keyboard, for example `Ctrl+Enter`, and returns how wide they are.
fn draw_keys(canvas: &mut Canvas, x: f32, y: f32, keys: &str, colors: Colors) -> f32 {
    const HEIGHT: f32 = 19.0;
    let font = Font::new(11.0, 500).align(Align::Center);
    let mut at = x;
    for key in single_keys(keys) {
        let width = (canvas.measure(key, font).ceil() + 11.0).max(20.0);
        let place = Rect::new(at, y, width, HEIGHT);
        canvas.fill(place, 4.5, colors.chip);
        canvas.outline(place, 4.5, 1.0, colors.line);
        canvas.text(key, Rect::new(at, y - 0.5, width, HEIGHT), font, colors.text);
        at += width + 3.0;
    }
    at - x - 3.0
}

fn keys_width(canvas: &mut Canvas, keys: &str) -> f32 {
    let font = Font::new(11.0, 500);
    single_keys(keys).map(|key| (canvas.measure(key, font).ceil() + 11.0).max(20.0) + 3.0).sum::<f32>() - 3.0
}

/// What to say instead of results, and why.
fn nothing(app: &App) -> (&'static str, String) {
    if app.lost.is_some() {
        let more = "RustySeek tries again by itself. Apps and settings can still be found.";
        return ("Files cannot be searched at the moment", more.into());
    }
    let note = app.query.notes.first().or(app.found.notes.first()).map(|note| capitalized(&harmless(note)));
    if app.is_unfinished() {
        return ("Something is missing in the filter", note.unwrap_or_default());
    }
    let why = match (note, app.progress()) {
        (Some(note), _) => note,
        (None, Some(progress)) => format!("{progress}. What is found there will appear by itself."),
        (None, None) => "Try fewer letters or another word.".into(),
    };
    ("Nothing found", why)
}

fn draw_nothing(app: &mut App, canvas: &mut Canvas, colors: Colors) {
    if app.is_blank() && app.page != Page::Table {
        return draw_welcome(app, canvas, colors);
    }
    // Something is on its way.
    if !app.is_answered() {
        return;
    }
    let center = |y: f32, height: f32| Rect::new(40.0, LIST + y, WIDTH - 80.0, height);
    let (title, why) = nothing(app);
    canvas.text(title, center(130.0, 26.0), Font::new(16.0, 600).align(Align::Center), colors.text);
    canvas.text(&why, center(160.0, 40.0), CELL.align(Align::Center).shorten(Shorten::Wrap), colors.muted);
    if app.lost.is_some() || app.is_unfinished() {
        return;
    }
    let mut ideas = Vec::new();
    if app.kind != 0 || filter::is_any(&app.text) {
        ideas.push(("Search without filters", Command::RemoveFilters));
    }
    if !app.options.show_hidden {
        ideas.push(("Include hidden files", Command::ToggleHidden));
    }
    let widths: Vec<f32> = ideas.iter().map(|(text, _)| canvas.measure(text, Font::new(12.5, 600)).ceil() + 24.0).collect();
    let mut x = (WIDTH - widths.iter().sum::<f32>() - 8.0 * (widths.len().max(1) - 1) as f32) / 2.0;
    for (text, command) in ideas {
        x += 8.0 + draw_chip(app, canvas, x, LIST + 200.0, Chip { text, symbol: None, is_on: false, is_right: false }, command, colors);
    }
}

/// Shown before anything has been opened.
fn draw_welcome(app: &mut App, canvas: &mut Canvas, colors: Colors) {
    let mut y = LIST + 22.0;
    canvas.text("Find anything on this PC", Rect::new(28.0, y, 600.0, 30.0), Font::new(21.0, 600), colors.text);
    y += 36.0;
    if let Some(key) = app.hotkey {
        let width = draw_keys(canvas, 28.0, y, &key.name(), colors);
        let because = app.taken_hotkey().map(|key| format!(", because {} belongs to another program", key.name()));
        let text = format!("opens this window from anywhere{}", because.unwrap_or_default());
        canvas.text(&text, Rect::new(28.0 + width + 9.0, y - 1.0, 640.0, 20.0), CELL, colors.muted);
    } else {
        canvas.text("Just begin to type.", Rect::new(28.0, y - 1.0, 500.0, 20.0), CELL, colors.muted);
    }
    y += 40.0;
    // For the first minutes of its life.
    let busy: Vec<Drive> = app.drives.iter().filter(|drive| !matches!(drive.state, State::Current | State::Trouble(_))).cloned().collect();
    if !busy.is_empty() {
        canvas.text("Your drives are being read. This is only needed once.", Rect::new(28.0, y, 600.0, 22.0), TITLE, colors.text);
        y += 28.0;
        for drive in busy.iter().take(6) {
            canvas.text(&drive_name(drive), Rect::new(28.0, y, 220.0, 24.0), CELL, colors.text);
            let bar = Rect::new(256.0, y + 10.0, 360.0, 4.0);
            canvas.fill(bar, 2.0, colors.line);
            if let State::Scanning(Some(percent)) = drive.state {
                canvas.fill(Rect { width: bar.width * f32::from(percent) / 100.0, ..bar }, 2.0, colors.accent);
            }
            canvas.text(&state_of(drive), Rect::new(628.0, y, WIDTH - 656.0, 24.0), SMALL_RIGHT, colors.muted);
            y += 28.0;
        }
        y += 14.0;
    }
    canvas.text("What you can type", Rect::new(28.0, y, 400.0, 22.0), TITLE, colors.text);
    let room = ((LIST + LIST_HEIGHT - y - 28.0) / 30.0) as usize;
    draw_examples(app, canvas, colors, y + 28.0, room.min(EXAMPLES.len()));
}

const KEYS: [(&str, &str); 13] = [
    ("Enter", "Open"),
    ("Ctrl+Enter", "Show in folder"),
    ("Ctrl+Shift+Enter", "Run as administrator"),
    ("Ctrl+C", "Copy the path"),
    ("Ctrl+Shift+C", "Copy the file"),
    ("Alt+Enter", "Properties"),
    ("Tab", "Browse all results"),
    ("Ctrl+S", "Sort"),
    ("Ctrl+F", "Filter"),
    ("Ctrl+1", "to 7: kinds of files"),
    ("Ctrl+H", "Hidden files on or off"),
    ("Ctrl+D", "Drives"),
    ("Esc", "Close"),
];

fn draw_help(app: &mut App, canvas: &mut Canvas, colors: Colors) {
    canvas.text("What you can type", Rect::new(28.0, LIST + 10.0, 400.0, 24.0), TITLE, colors.text);
    draw_examples(app, canvas, colors, LIST + 40.0, EXAMPLES.len());
    let small = CELL.shorten(Shorten::Wrap);
    let more = "Click an example to try it. Everything can be combined:\next:pdf modified:thisyear !draft invoice";
    canvas.text(more, Rect::new(28.0, LIST + 300.0, 460.0, 44.0), small, colors.muted);
    canvas.line((512.5, LIST + 14.0), (512.5, LIST + LIST_HEIGHT - 14.0), 1.0, colors.line);
    canvas.text("Keys", Rect::new(536.0, LIST + 10.0, 200.0, 24.0), TITLE, colors.text);
    for (i, (keys, meaning)) in KEYS.into_iter().enumerate() {
        let y = LIST + 42.0 + 30.5 * i as f32;
        let width = draw_keys(canvas, 536.0, y, keys, colors);
        let x = 536.0 + width + 9.0;
        canvas.text(meaning, Rect::new(x, y - 1.0, WIDTH - 20.0 - x, 21.0), CELL, colors.muted);
    }
}

/// Something on the page with the options.
pub struct Choice {
    title: &'static str,
    pub text: String,
    control: Control,
    pub command: Command,
}

impl Choice {
    /// For screen readers.
    pub fn spoken(&self) -> String {
        let state = match &self.control {
            Control::Switch(true) => "on",
            Control::Switch(false) => "off",
            Control::Button(text) => text,
            Control::Themes(theme) => THEMES.iter().find(|(_, other)| other == theme).map_or("", |(name, _)| name),
        };
        format!("{}, {state}. {}", self.title, self.text)
    }
}

enum Control {
    Switch(bool),
    Button(String),
    Themes(Theme),
}

/// From right to left.
const THEMES: [(&str, Theme); 3] = [("Dark", Theme::Dark), ("Light", Theme::Light), ("Windows", Theme::System)];

/// Whether something on the page with the options cannot be taken back by another click.
pub fn is_serious(app: &App, row: u64) -> bool {
    choices(app).get(row as usize).is_some_and(|choice| matches!(choice.command, Command::ForgetAll | Command::Quit))
}

pub fn choices(app: &App) -> Vec<Choice> {
    let choice = |title, text: &str, control, command| Choice { title, text: text.into(), control, command };
    let options = &app.options;
    let hotkey = match app.hotkey {
        _ if app.is_recording => "Press the keys".into(),
        Some(key) => key.name(),
        None => "None".into(),
    };
    let shortcut = match app.taken_hotkey() {
        _ if app.is_recording => "Hold Ctrl, Alt, Shift or the Windows key and press another one. Esc keeps the old one.".into(),
        Some(key) => format!("Opens this window from anywhere. {} belongs to another program.", key.name()),
        None => "Opens this window from anywhere, except from games that fill the screen".into(),
    };
    let known = match app.local.history.all.len() {
        0 => "Nothing is remembered at the moment".into(),
        1 => "One thing is remembered".into(),
        more => format!("{more} things are remembered"),
    };
    let forget = if app.is_asked_to_forget() { "Forget everything?" } else { "Forget" };
    let files: u64 = app.drives.iter().map(|drive| drive.entries).sum();
    let drives = app.drives.len();
    let drives = format!("{} files and folders on {drives} {}", count(files), if drives == 1 { "drive" } else { "drives" });
    vec![
        choice("Shortcut", &shortcut, Control::Button(hotkey), Command::Shortcut),
        choice("Colors", "Light, dark, or the same as Windows", Control::Themes(options.theme), Command::NextTheme),
        choice(
            "Hidden and system files",
            "Shows them in the results. Ctrl+H switches this at any time.",
            Control::Switch(options.show_hidden),
            Command::ToggleHidden,
        ),
        choice(
            "Start with Windows",
            "So that the shortcut works as soon as you have signed in",
            Control::Switch(options.start_with_windows),
            Command::ToggleStart,
        ),
        choice(
            "Remember what I open",
            "Things you use often come first. The list stays on this PC.",
            Control::Switch(options.remember),
            Command::ToggleRemember,
        ),
        choice("Forget what I opened", &known, Control::Button(forget.into()), Command::ForgetAll),
        choice("Drives", &drives, Control::Button("Show".into()), Command::Go(Page::Drives)),
        choice(
            concat!("RustySeek ", env!("CARGO_PKG_VERSION")),
            "Free and open source. No account, no ads, and nothing leaves this PC.",
            Control::Button("Website".into()),
            Command::Website,
        ),
        choice("Quit", "The shortcut does nothing until you start RustySeek again", Control::Button("Quit".into()), Command::Quit),
    ]
}

fn draw_options(app: &mut App, canvas: &mut Canvas, colors: Colors) {
    for (at, choice) in choices(app).into_iter().enumerate() {
        let (at, y) = (at as u64, LIST + ROW * at as f32);
        let colors = draw_line(app, canvas, colors, at, Rect::new(8.0, y + 1.0, WIDTH - 24.0, ROW - 2.0));
        canvas.text(choice.title, Rect::new(28.0, y + 5.0, 440.0, 21.0), TITLE, colors.text);
        canvas.text(&choice.text, Rect::new(28.0, y + 26.0, 500.0, 17.0), SMALL, colors.muted);
        let right = WIDTH - 32.0;
        match choice.control {
            Control::Switch(is_on) => {
                let place = Rect::new(right - 40.0, y + 14.0, 40.0, 22.0);
                let (fill, knob) = if is_on { (colors.accent, colors.on_accent) } else { (colors.line, colors.muted) };
                if !is_on && colors.is_strong() {
                    canvas.outline(place, 11.0, 1.5, colors.line);
                } else {
                    canvas.fill(place, 11.0, fill);
                }
                canvas.fill(Rect::new(if is_on { place.right() - 18.0 } else { place.x + 4.0 }, place.y + 4.0, 14.0, 14.0), 7.0, knob);
            }
            Control::Button(text) => {
                let is_on = app.is_recording && choice.command == Command::Shortcut;
                draw_chip(app, canvas, right, y + 11.0, Chip { text: &text, symbol: None, is_on, is_right: true }, choice.command, colors);
            }
            Control::Themes(current) => {
                let mut x = right;
                for (text, theme) in THEMES {
                    let chip = Chip { text, symbol: None, is_on: current == theme, is_right: true };
                    x -= draw_chip(app, canvas, x, y + 11.0, chip, Command::Theme(theme), colors) + 6.0;
                }
            }
        }
    }
}

/// A line on the page with the drives.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DriveLine {
    Title(usize),
    Details(usize),
    /// The place in the list of unreadable things of a drive.
    Unreadable(usize, usize),
    Space,
}

pub fn drive_lines(app: &App) -> Vec<DriveLine> {
    let mut lines = Vec::new();
    for (i, drive) in app.drives.iter().enumerate() {
        lines.extend([DriveLine::Title(i), DriveLine::Details(i)]);
        let unreadable = app.unreadable.get(&drive.mount).filter(|_| drive.unreadable > 0).map_or(0, Vec::len);
        lines.extend((0..unreadable).map(|at| DriveLine::Unreadable(i, at)));
        lines.push(DriveLine::Space);
    }
    lines.pop();
    lines
}

/// `Data (D:)`, or only the letter.
pub fn drive_name(drive: &Drive) -> String {
    let letter = drive.mount.trim_end_matches('\\');
    if drive.label.is_empty() { letter.into() } else { format!("{} ({letter})", harmless(&drive.label)) }
}

fn state_of(drive: &Drive) -> String {
    match &drive.state {
        State::Starting => "Opening".into(),
        State::Scanning(Some(percent)) => format!("{percent}%"),
        State::Scanning(None) => format!("{} so far", count(drive.entries)),
        State::CatchingUp => "Checking what has changed".into(),
        State::Current => "Up to date".into(),
        State::Trouble(why) => capitalized(why),
    }
}

fn details_of(drive: &Drive) -> Vec<String> {
    let mut details = vec![format!("{} files and folders", count(drive.entries))];
    if !drive.file_system.is_empty() {
        details.insert(0, drive.file_system.clone());
    }
    if drive.unreadable > 0 {
        details.push(format!("{} could not be read", count(drive.unreadable.into())));
    }
    details
}

fn unreadable(app: &App, drive: usize, item: usize) -> Option<&(String, String)> {
    app.unreadable.get(&app.drives[drive].mount)?.get(item)
}

/// Ends of sentences become sentences of their own. The name of a filter stays as it has to be typed.
fn capitalized(text: &str) -> String {
    if text.split_whitespace().next().is_some_and(|word| word.ends_with(':')) {
        return text.into();
    }
    let mut letters = text.chars();
    letters.next().map_or(String::new(), |first| first.to_uppercase().chain(letters).collect())
}

/// What to say instead of the drives.
fn why_no_drives(app: &App) -> (&'static str, String) {
    match &app.lost {
        Some(why) => ("Files cannot be searched at the moment", format!("{why}. RustySeek tries again by itself.")),
        None => ("No drive has been found yet", String::new()),
    }
}

/// What a screen reader says about what is selected or, where nothing can be selected, about the page.
pub fn spoken(app: &App) -> Option<String> {
    let of = format!("{} of {}", app.selected + 1, count(app.count()));
    Some(match (app.page, app.row(app.selected)) {
        (Page::Search | Page::Table, Some(row)) if row.place.is_empty() => format!("{}, {of}", row.name),
        (Page::Search | Page::Table, Some(row)) => format!("{}, {}, {of}", row.name, row.place),
        (Page::Search, None) if app.count() > 0 => format!("{}, {of}", show_all(app)),
        (Page::Search | Page::Table, None) if app.count() == 0 && (app.page == Page::Table || !app.is_blank()) => {
            let (title, why) = nothing(app);
            format!("{title}. {why}")
        }
        (Page::Search | Page::Table, None) => return None,
        (Page::Options, _) => choices(app).into_iter().nth(app.selected as usize)?.spoken(),
        (Page::Help, _) => {
            let examples = EXAMPLES.iter().map(|(text, meaning)| format!("{text}: {meaning}"));
            let keys = KEYS.iter().map(|(keys, meaning)| {
                let between = if meaning.starts_with("to ") { " " } else { ": " };
                format!("{keys}{between}{meaning}")
            });
            examples.chain(keys).collect::<Vec<_>>().join("\n")
        }
        (Page::Drives, _) if app.drives.is_empty() => {
            let (title, why) = why_no_drives(app);
            format!("{title}. {why}")
        }
        (Page::Drives, _) => {
            let lines = drive_lines(app).into_iter().skip(app.top as usize).take(DRIVE_ROWS as usize);
            let text = |line| match line {
                DriveLine::Title(at) => Some(format!("{}, {}", drive_name(&app.drives[at]), state_of(&app.drives[at]))),
                DriveLine::Details(at) => Some(details_of(&app.drives[at]).join(", ")),
                DriveLine::Unreadable(at, item) => unreadable(app, at, item).map(|(path, reason)| format!("{path}: {reason}")),
                DriveLine::Space => None,
            };
            lines.filter_map(text).collect::<Vec<_>>().join("\n")
        }
    })
}

fn draw_drives(app: &App, canvas: &mut Canvas, colors: Colors) {
    if app.drives.is_empty() {
        let (title, why) = why_no_drives(app);
        let large = Font::new(16.0, 600).align(Align::Center);
        canvas.text(title, Rect::new(0.0, LIST + 140.0, WIDTH, 26.0), large, colors.text);
        canvas.text(&why, Rect::new(40.0, LIST + 170.0, WIDTH - 80.0, 22.0), CELL.align(Align::Center), colors.muted);
        return;
    }
    let lines = drive_lines(app);
    for (i, line) in lines.iter().skip(app.top as usize).take(DRIVE_ROWS as usize).enumerate() {
        let y = LIST + DRIVE_ROW * i as f32;
        match *line {
            DriveLine::Title(at) => {
                let drive = &app.drives[at];
                canvas.text(&drive_name(drive), Rect::new(28.0, y + 4.0, 380.0, DRIVE_ROW), Font::new(15.0, 600), colors.text);
                let color = match drive.state {
                    State::Current => colors.accent,
                    State::Trouble(_) => colors.warning,
                    _ => colors.muted,
                };
                canvas.text(&state_of(drive), Rect::new(420.0, y + 4.0, WIDTH - 452.0, DRIVE_ROW), CELL.align(Align::Right), color);
            }
            DriveLine::Details(at) => {
                let drive = &app.drives[at];
                let details = details_of(drive).join("  \u{00B7}  ");
                canvas.text(&details, Rect::new(28.0, y, 560.0, 20.0), CELL, colors.muted);
                let bar = Rect::new(28.0, y + 23.0, WIDTH - 60.0, 3.0);
                canvas.fill(bar, 1.5, colors.line);
                let share = match drive.state {
                    State::Current | State::CatchingUp => 1.0,
                    State::Scanning(Some(percent)) => f32::from(percent) / 100.0,
                    _ => 0.0,
                };
                if share > 0.0 {
                    canvas.fill(Rect { width: bar.width * share, ..bar }, 1.5, colors.accent);
                }
            }
            DriveLine::Unreadable(at, item) => {
                if let Some((path, reason)) = unreadable(app, at, item) {
                    canvas.text(&harmless(path), Rect::new(28.0, y, 470.0, DRIVE_ROW), PATH, colors.text);
                    canvas.text(&capitalized(&harmless(reason)), Rect::new(510.0, y, WIDTH - 542.0, DRIVE_ROW), SMALL_RIGHT, colors.muted);
                }
            }
            DriveLine::Space => {}
        }
    }
}

/// Place and height of the part that can be dragged.
pub fn thumb(app: &App) -> Option<(f32, f32)> {
    let (all, lines) = (app.count(), app.lines());
    if all <= lines {
        return None;
    }
    let height = (LIST_HEIGHT * lines as f32 / all as f32).max(36.0);
    Some((LIST + (LIST_HEIGHT - height) * (app.top as f64 / (all - lines) as f64) as f32, height))
}

/// The first line on the screen when that part begins at this height.
pub fn scrolled_to(app: &App, y: f32) -> u64 {
    let Some((_, height)) = thumb(app) else { return 0 };
    let share = ((y - LIST) / (LIST_HEIGHT - height)).clamp(0.0, 1.0);
    (f64::from(share) * (app.count() - app.lines()) as f64).round() as u64
}

fn draw_scrollbar(app: &mut App, canvas: &mut Canvas, colors: Colors) {
    let Some((y, height)) = thumb(app) else { return };
    let is_wide = app.hover == Some(Spot::Scrollbar);
    let width = if is_wide { 7.0 } else { 4.0 };
    canvas.fill(Rect::new(WIDTH - 4.0 - width, y, width, height), width / 2.0, Color(colors.muted.0, if is_wide { 0.7 } else { 0.4 }));
    app.spots.push((SCROLLBAR, Spot::Scrollbar));
}

fn draw_status(app: &mut App, canvas: &mut Canvas, colors: Colors) {
    let place = Rect::new(0.0, HEIGHT - STATUS, WIDTH, STATUS);
    canvas.line((0.0, place.y - 0.5), (WIDTH, place.y - 0.5), 1.0, colors.line);
    let mut x = WIDTH - 16.0;
    // What is under the mouse explains itself, otherwise the most important keys are shown.
    let hints = match app.hover.as_ref().and_then(|spot| hint_of(app, spot)) {
        Some(hint) => vec![hint],
        // What went wrong can be long, and is more important.
        None if app.message().is_some_and(|message| message.is_bad) => Vec::new(),
        None => hints(app),
    };
    for (keys, text) in hints.into_iter().rev() {
        x -= canvas.measure(text, SMALL).ceil();
        canvas.text(text, Rect::new(x, place.y, 400.0, STATUS), SMALL, colors.muted);
        if !keys.is_empty() {
            x -= keys_width(canvas, keys) + 6.0;
            draw_keys(canvas, x, place.y + 9.5, keys, colors);
        }
        x -= 14.0;
    }
    let (text, color, dot) = status(app, colors);
    let spot = Spot::Do(Command::Go(Page::Drives));
    canvas.fill(Rect::new(18.0, place.y + STATUS / 2.0 - 3.5, 7.0, 7.0), 3.5, dot);
    let left = Rect::new(33.0, place.y, (x - 33.0).max(100.0), STATUS);
    let width = canvas.text(&harmless(&text), left, SMALL, if app.hover.as_ref() == Some(&spot) { colors.text } else { color });
    app.spots.push((Rect::new(10.0, place.y, width + 30.0, STATUS), spot));
}

pub type Hint = (&'static str, &'static str);

/// The keys that are of use at the moment, for the lower right.
pub fn hints(app: &App) -> Vec<Hint> {
    match app.page {
        Page::Drives | Page::Help => vec![("Esc", "Back")],
        Page::Options => vec![("Enter", "Change"), ("Esc", "Back")],
        Page::Table if app.count() == 0 => vec![("Tab", "Best results"), ("F1", "Help")],
        Page::Table => vec![("Enter", "Open"), ("Ctrl+Enter", "Show in folder"), ("Tab", "Best results")],
        Page::Search if app.count() == 0 => vec![("Tab", "Browse all files"), ("F1", "Help")],
        Page::Search => match app.row(app.selected).map(|row| row.target) {
            Some(Target::File(_)) => vec![("Enter", "Open"), ("Ctrl+Enter", "Show in folder"), ("Tab", "Browse all")],
            Some(Target::App(_) | Target::Setting(_)) => vec![("Enter", "Open"), ("Tab", "Browse all")],
            // The line after the best results.
            None => vec![("Enter", "Show all")],
        },
    }
}

/// What a click does, and the keys for the same.
fn hint_of(app: &App, spot: &Spot) -> Option<Hint> {
    let (Spot::Do(command) | Spot::OnRow(_, command)) = spot else { return None };
    Some(match command {
        Command::Go(page) if *page == app.page => ("Esc", "Back"),
        Command::Reveal => ("Ctrl+Enter", "Show in folder"),
        Command::Copy => ("Ctrl+C", "Copy the path"),
        Command::RowMenu => ("Shift+F10", "More"),
        Command::ToggleTable => ("Tab", "All results in a table that can be sorted"),
        Command::FilterMenu => ("Ctrl+F", "Only some sizes, dates or drives"),
        Command::Go(Page::Drives) => ("Ctrl+D", "Drives, and what could not be read"),
        Command::Go(Page::Options) => ("Ctrl+,", "Options"),
        Command::Go(Page::Help) => ("F1", "Help"),
        Command::SortBy(Order::Disk) => ("Ctrl+S", "Sort by drive, then by name"),
        Command::SortBy(_) => ("Ctrl+S", "Sort"),
        Command::Type(_) => ("", "Try this"),
        Command::Kind(0) => ("Ctrl+1", "Everything"),
        Command::Kind(1) => ("Ctrl+2", "Only folders"),
        Command::Kind(2) => ("Ctrl+3", "Only documents"),
        Command::Kind(3) => ("Ctrl+4", "Only pictures"),
        Command::Kind(4) => ("Ctrl+5", "Only videos"),
        Command::Kind(5) => ("Ctrl+6", "Only music"),
        Command::Kind(6) => ("Ctrl+7", "Only programs"),
        _ => return None,
    })
}

/// The text at the lower left, its colour, and that of the dot before it.
fn status(app: &App, colors: Colors) -> (String, Color, Color) {
    let state = if app.lost.is_some() || app.drives.iter().any(|drive| matches!(drive.state, State::Trouble(_))) {
        colors.warning
    } else if app.progress().is_some() || app.drives.is_empty() {
        colors.muted
    } else {
        colors.accent
    };
    if let Some(message) = app.message() {
        let color = if message.is_bad { colors.warning } else { colors.text };
        return (message.text.clone(), color, if message.is_bad { color } else { colors.accent });
    }
    if let Some(why) = &app.lost {
        return (why.clone(), colors.warning, state);
    }
    if app.is_unfinished() {
        return (String::new(), colors.muted, state);
    }
    // The results are only for the other words.
    if let Some(note) = app.query.notes.first() {
        return (capitalized(note), colors.warning, state);
    }
    if app.is_answered() && matches!(app.page, Page::Search | Page::Table) && (!app.is_blank() || app.page == Page::Table) {
        let (exact, similar) = (app.found.total, app.found.similar);
        let text = match (exact, similar) {
            (0, 0) if app.count() > 0 => "No files".into(),
            (0, 0) => "No results".into(),
            (0, similar) => format!("{} with a similar name", count(similar)),
            (1, 0) => "1 result".into(),
            (exact, similar) => format!("{} results", count(exact + similar)),
        };
        let time = (app.took.as_secs_f64() * 1e3).max(1.0);
        let text = match &app.reading {
            Some(reading) => format!("{text} for \u{201C}{}\u{201D}, in another keyboard layout", reading.trim()),
            None if exact + similar == 0 => text,
            // Something that only the service can know.
            None if !app.found.notes.is_empty() => format!("{text}, but {}", app.found.notes.join(", ")),
            None => format!("{text} in {time:.0} ms"),
        };
        return (app.progress().map_or(text.clone(), |progress| format!("{text}  \u{00B7}  {progress}")), colors.muted, state);
    }
    if let Some(progress) = app.progress() {
        return (progress, colors.muted, state);
    }
    let files: u64 = app.drives.iter().map(|drive| drive.entries).sum();
    let text = if app.drives.is_empty() { "Connecting".into() } else { format!("{} files and folders, up to date", count(files)) };
    (text, colors.muted, state)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_are_drawn_one_by_one() {
        let keys = |text| single_keys(text).collect::<Vec<_>>();
        assert_eq!([keys("Enter"), keys("+")], [["Enter"], ["+"]]);
        assert_eq!([keys("Ctrl+Shift+C"), keys("Ctrl+Alt++")], [["Ctrl", "Shift", "C"], ["Ctrl", "Alt", "+"]]);
    }
}
