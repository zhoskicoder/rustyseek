//! A window that nobody sees, for tests.
//!
//! It is a real window with a real text box and goes through the same functions, but it stays cloaked and far
//! from the screen, and nothing leaves it: no key combination is registered, the clipboard stays as it is, menus choose what the
//! test has prepared, and the picture is drawn into memory.

use std::collections::{HashMap, VecDeque};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::Graphics::Gdi::{BitBlt, GetDC, IntersectClipRect, ReleaseDC, RestoreDC, SRCCOPY, SaveDC, SetViewportOrgEx};
use windows::Win32::UI::Input::KeyboardAndMouse::{GetKeyboardState, SetKeyboardState};
use windows::Win32::UI::WindowsAndMessaging::{
    DispatchMessageW, MSG, MsgWaitForMultipleObjects, PM_REMOVE, PRF_CLIENT, PRF_ERASEBKGND, PeekMessageW, QS_ALLINPUT, SWP_NOACTIVATE,
    SWP_NOZORDER, SendMessageW, SetWindowPos, TranslateMessage, WM_ACTIVATE, WM_KEYDOWN, WM_LBUTTONDBLCLK, WM_LBUTTONDOWN, WM_LBUTTONUP,
    WM_MOUSEMOVE, WM_PRINT, WM_RBUTTONUP, WM_SYSKEYDOWN,
};

use crate::draw::{Picture, Rect};
use crate::hotkey::Hotkey;
use crate::memory::Memory;
use crate::menu::MenuItem;
use crate::window::{Event, Keys, Ui};

/// What would have happened outside of the window.
#[derive(Debug, Default)]
pub struct Recorded {
    /// Key combinations that other programs have already.
    pub taken: Vec<Hotkey>,
    pub hotkey: Option<Hotkey>,
    /// A game fills the screen.
    pub is_playing: bool,
    /// What texts would be in the other keyboard layouts.
    pub layouts: HashMap<String, Vec<String>>,
    /// Combinations that type something.
    pub typed: HashMap<Hotkey, char>,
    pub clipboard: Option<String>,
    /// The last thing for screen readers.
    pub said: Option<String>,
    /// What to choose in the next menus. Without an answer nothing is chosen.
    pub answers: VecDeque<u32>,
    pub menus: Vec<Vec<MenuItem>>,
    pub notes: Vec<String>,
    pub tray: Option<String>,
    pub has_quit: bool,
    /// See [`Ui::draw_into_window`].
    pub(crate) is_real: bool,
}

impl Memory {
    /// What has been drawn, together with the text box, which draws itself.
    fn picture(&self, edit: HWND, place: Rect) -> Picture {
        // SAFETY: the context and the text box exist.
        unsafe {
            let state = SaveDC(self.context);
            let _ = SetViewportOrgEx(self.context, place.x as i32, place.y as i32, None);
            IntersectClipRect(self.context, 0, 0, place.width as i32, place.height as i32);
            let how = LPARAM((PRF_CLIENT | PRF_ERASEBKGND) as isize);
            SendMessageW(edit, WM_PRINT, Some(WPARAM(self.context.0 as usize)), Some(how));
            let _ = RestoreDC(self.context, state);
        }
        self.copy()
    }
}

impl Ui {
    /// Lets Windows do what is due and returns the next event.
    pub fn next_event(&self, patience: Duration) -> Option<Event> {
        let end = Instant::now() + patience;
        loop {
            if let Some(event) = self.take_waiting() {
                return Some(event);
            }
            let mut message = MSG::default();
            // SAFETY: the message is writable. These are the usual steps for each message.
            unsafe {
                if PeekMessageW(&mut message, None, 0, 0, PM_REMOVE).as_bool() {
                    let _ = TranslateMessage(&message);
                    DispatchMessageW(&message);
                    continue;
                }
                let left = end.saturating_duration_since(Instant::now()).as_millis() as u32;
                if left == 0 {
                    return None;
                }
                MsgWaitForMultipleObjects(None, false, left, QS_ALLINPUT);
            }
        }
    }

    /// Draws into the window from now on, like the real program, and not into memory. It has to be shown already.
    pub fn draw_into_window(&self) {
        self.recorded().is_real = true;
        // Outside of the screen nobody can draw. It stays cloaked, so there is nothing to see.
        // SAFETY: the window belongs to this thread.
        let _ = unsafe { SetWindowPos(self.window(), None, 0, 0, 100, 100, SWP_NOZORDER | SWP_NOACTIVATE) };
    }

    /// What Windows has got of the window, which is 100 pixels wide and high in tests.
    pub fn picture_of_window(&self) -> Picture {
        let size = (100, 100);
        let memory = Memory::blank(size).expect("Windows has memory for a picture");
        // SAFETY: both contexts exist, and that of the window is given back.
        unsafe {
            let context = GetDC(Some(self.window()));
            let _ = BitBlt(memory.context, 0, 0, size.0 as i32, size.1 as i32, Some(context), 0, 0, SRCCOPY);
            ReleaseDC(Some(self.window()), context);
        }
        memory.copy()
    }

    /// The window as the user would see it.
    pub fn picture(&self) -> Option<Picture> {
        let scale = self.scale();
        let place = self.text_place();
        let place = Rect::new(place.x * scale, place.y * scale, place.width * scale, place.height * scale);
        self.memory().as_ref().map(|memory| memory.picture(self.edit(), place))
    }

    /// Presses a key in the text box, given by the number that Windows has for it.
    pub fn send_key(&self, code: u8, keys: Keys) {
        let mut before = [0; 256];
        // SAFETY: the arrays have the right length. The state belongs only to this thread and is put back.
        unsafe {
            let _ = GetKeyboardState(&mut before);
            let mut held = before;
            for (code, is_held) in [(0x11, keys.control), (0x10, keys.shift), (0x12, keys.alt)] {
                held[code] = if is_held { 0x80 } else { 0 };
            }
            let _ = SetKeyboardState(&held);
            let message = if keys.alt && !keys.control { WM_SYSKEYDOWN } else { WM_KEYDOWN };
            SendMessageW(self.edit(), message, Some(WPARAM(code.into())), Some(LPARAM(1)));
            let _ = SetKeyboardState(&before);
        }
    }

    fn send_mouse(&self, message: u32, x: f32, y: f32) {
        let at = |length: f32| (length * self.scale()).round() as i32 as isize & 0xFFFF;
        // SAFETY: only passes numbers.
        unsafe { SendMessageW(self.window(), message, Some(WPARAM(0)), Some(LPARAM(at(y) << 16 | at(x)))) };
    }

    pub fn send_move(&self, x: f32, y: f32) {
        self.send_mouse(WM_MOUSEMOVE, x, y);
    }

    pub fn send_press(&self, x: f32, y: f32) {
        self.send_mouse(WM_LBUTTONDOWN, x, y);
    }

    pub fn send_release(&self, x: f32, y: f32) {
        self.send_mouse(WM_LBUTTONUP, x, y);
    }

    pub fn send_click(&self, x: f32, y: f32) {
        self.send_press(x, y);
        self.send_release(x, y);
    }

    /// The second half of a double click.
    pub fn send_second_click(&self, x: f32, y: f32) {
        self.send_mouse(WM_LBUTTONDBLCLK, x, y);
        self.send_release(x, y);
    }

    pub fn send_double_click(&self, x: f32, y: f32) {
        self.send_click(x, y);
        self.send_second_click(x, y);
    }

    /// Another window comes to the front, or this one.
    pub fn send_activation(&self, is_active: bool) {
        // SAFETY: only passes numbers.
        unsafe { SendMessageW(self.window(), WM_ACTIVATE, Some(WPARAM(is_active.into())), Some(LPARAM(0))) };
    }

    pub fn send_right_click(&self, x: f32, y: f32) {
        self.send_mouse(WM_RBUTTONUP, x, y);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::draw::{Color, Font, Shorten};
    use crate::window::Key;

    const WHITE: Color = Color::solid(0xFFFFFF);
    const BLACK: Color = Color::solid(0);
    const SOON: Duration = Duration::from_millis(20);

    fn window(scale: f32) -> std::rc::Rc<Ui> {
        let ui = Ui::for_tests(scale);
        ui.set_size(300.0, 100.0);
        ui.place_text(Rect::new(10.0, 10.0, 200.0, 30.0), 20.0);
        ui.set_colors(true, WHITE, BLACK, Color::solid(0xFF0000), WHITE, WHITE);
        ui.set_hint("Search");
        ui
    }

    fn events(ui: &Ui) -> Vec<Event> {
        std::iter::from_fn(|| ui.next_event(SOON)).collect()
    }

    #[test]
    fn the_picture_shows_the_drawing_and_the_text_box() {
        for scale in [1.0, 1.5] {
            let ui = window(scale);
            ui.show(|_| {});
            let width = std::cell::Cell::new(0.0);
            let draw = || {
                ui.paint(|canvas| {
                    canvas.clear(BLACK);
                    canvas.fill(Rect::new(0.0, 90.0, 10.0, 10.0), 0.0, Color::solid(0x00FF00));
                    let font = Font::new(13.0, 400);
                    width.set(canvas.marked_text("Größe", &[0..2, 2..9, 3..4], Rect::new(100.0, 60.0, 100.0, 20.0), font, WHITE, WHITE));
                });
                ui.picture().unwrap()
            };
            let picture = draw();
            assert_eq!((picture.width, picture.height), ((300.0 * scale) as u32, (100.0 * scale) as u32));
            let pixel = |picture: &Picture, x: f32, y: f32| {
                let at = ((y * scale) as usize * picture.width as usize + (x * scale) as usize) * 4;
                picture.pixels[at..at + 3].to_vec()
            };
            assert_eq!(pixel(&picture, 5.0, 95.0), [0, 255, 0]);
            assert!((30.0..50.0).contains(&width.get()), "{width:?}");
            // The hint is red, and the text is white.
            let count = |picture: &Picture, wanted: fn(&[u8]) -> bool| picture.pixels.chunks(4).filter(|pixel| wanted(pixel)).count();
            assert!(count(&picture, |p| p[2] > 200 && p[1] < 60) > 20);
            ui.type_character('W');
            let picture = draw();
            assert_eq!(count(&picture, |p| p[2] > 200 && p[1] < 60 && p[0] < 60), 0);
            let white = (0..40).filter(|x| pixel(&picture, 10.0 + *x as f32 / 2.0, 22.0).iter().all(|part| *part > 200)).count();
            assert!(white > 2, "the letter W is there: {white}");
        }
    }

    #[test]
    fn a_name_that_is_too_long_keeps_its_type() {
        let ui = window(1.0);
        let picture = |name: &str, shorten: Shorten| {
            ui.paint(|canvas| {
                canvas.clear(BLACK);
                canvas.text(name, Rect::new(0.0, 60.0, 150.0, 20.0), Font::new(13.0, 400).shorten(shorten), WHITE);
            });
            ui.picture().unwrap()
        };
        let long = "The minutes of a meeting that nobody can remember any more";
        let (document, picture_of_it) = (format!("{long}.docx"), format!("{long}.jpg"));
        assert!(picture(&document, Shorten::Name) != picture(&picture_of_it, Shorten::Name));
        assert!(picture(&document, Shorten::End) == picture(&picture_of_it, Shorten::End));
        // As long as there is room, it makes no difference.
        assert!(picture("Minutes.docx", Shorten::Name) == picture("Minutes.docx", Shorten::End));
    }

    #[test]
    fn the_drawing_reaches_the_window() {
        let ui = window(1.0);
        ui.show(|_| {});
        ui.draw_into_window();
        for color in [0x123456, 0xFEDCBA] {
            ui.paint(|canvas| {
                canvas.clear(Color::solid(color));
                canvas.fill(Rect::new(0.0, 60.0, 30.0, 30.0), 0.0, Color::solid(0x00FF00));
            });
            let picture = ui.picture_of_window();
            let pixel = |x: usize, y: usize| u32::from_le_bytes(picture.pixels[(y * 100 + x) * 4..][..4].try_into().unwrap()) & 0xFF_FFFF;
            assert_eq!([pixel(5, 5), pixel(15, 75), pixel(60, 75)], [color, 0x00FF00, color]);
        }
    }

    #[test]
    fn keys_and_clicks_arrive() {
        let ui = window(1.25);
        ui.send_key(0x28, Keys::default());
        ui.send_key(0x43, Keys { control: true, ..Keys::default() });
        ui.send_click(30.0, 80.0);
        ui.send_right_click(1.0, 2.0);
        let expected = [
            Event::Key(Key::Down, Keys::default()),
            Event::Key(Key::Letter('C'), Keys { control: true, ..Keys::default() }),
            Event::Press { x: 30.4, y: 80.0, is_double: false },
            Event::Release(Some((30.4, 80.0))),
            Event::RightClick(0.8, 2.4),
        ];
        assert_eq!(events(&ui), expected);
    }

    #[test]
    fn coming_back_at_once_is_not_leaving() {
        let ui = window(1.0);
        ui.send_activation(false);
        ui.send_activation(true);
        assert_eq!(events(&ui), []);
        ui.send_activation(false);
        assert_eq!(events(&ui), [Event::Deactivated]);
        ui.send_activation(false);
        ui.hide();
        assert_eq!(events(&ui), []);
    }

    #[test]
    fn copying_means_the_text_only_if_the_user_has_selected_it() {
        let ui = window(1.0);
        let (control, shift) = (Keys { control: true, ..Keys::default() }, Keys { shift: true, ..Keys::default() });
        let copy = Event::Key(Key::Letter('C'), control);
        let copies = |ui: &Ui| {
            ui.send_key(0x11, control);
            ui.send_key(0x43, control);
            events(ui)
        };
        ui.set_text("annual report");
        ui.select_all();
        assert_eq!(copies(&ui), [Event::Text, copy.clone()]);
        // With Shift and Home.
        ui.send_key(0x23, Keys::default());
        ui.send_key(0x24, shift);
        assert_eq!(copies(&ui), []);
        // Now the user is interested in the results.
        ui.send_key(0x28, Keys::default());
        assert_eq!(copies(&ui), [Event::Key(Key::Down, Keys::default()), copy]);
    }

    #[test]
    fn a_new_shortcut_can_be_pressed() {
        let ui = window(1.0);
        ui.record(true);
        ui.send_key(0x12, Keys { alt: true, ..Keys::default() });
        ui.send_key(0x20, Keys { alt: true, ..Keys::default() });
        assert_eq!(events(&ui), [Event::Recorded(Some(Hotkey::ALT_SPACE))]);
        // Only once.
        ui.send_key(0x1B, Keys::default());
        ui.record(true);
        ui.send_key(0x1B, Keys::default());
        assert_eq!(events(&ui), [Event::Key(Key::Escape, Keys::default()), Event::Recorded(None)]);
    }

    #[test]
    fn games_are_not_interrupted() {
        let ui = window(1.0);
        ui.press_hotkey();
        assert_eq!(events(&ui), [Event::Hotkey]);
        ui.recorded().is_playing = true;
        ui.press_hotkey();
        assert_eq!(events(&ui), []);
        // It can be closed at any time.
        ui.show(|_| ());
        ui.press_hotkey();
        assert!(events(&ui).contains(&Event::Hotkey));
    }

    #[test]
    fn nothing_leaves_a_test() {
        let ui = window(1.0);
        ui.recorded().taken.push(Hotkey::ALT_SPACE);
        assert!(!ui.set_hotkey(Some(Hotkey::ALT_SPACE)) && ui.set_hotkey(Some(Hotkey::COMMON[1])));
        ui.copy(&[65]).unwrap();
        ui.recorded().answers.push_back(3);
        assert_eq!((ui.menu(&[], None), ui.menu(&[], None)), (Some(3), None));
        ui.notify("a", "b");
        ui.quit();
        let recorded = ui.recorded();
        assert_eq!((recorded.clipboard.as_deref(), recorded.menus.len(), recorded.notes.len(), recorded.has_quit), (Some("A"), 2, 1, true));
    }
}
