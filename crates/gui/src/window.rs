//! The window: its text box, keys, mouse, timers, and the icon next to the clock.
//!
//! Windows can call the window at any time, even while it is still busy with something else, for example
//! with a menu. Everything becomes an [`Event`], and events that come while one is being handled wait.

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::ffi::c_void;
use std::io;
use std::ops::Range;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::rc::Rc;
use std::time::Duration;

use windows::Win32::Foundation::{COLORREF, GlobalFree, HANDLE, HGLOBAL, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Dwm::{
    DWMWA_BORDER_COLOR, DWMWA_CLOAK, DWMWA_USE_IMMERSIVE_DARK_MODE, DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_ROUND, DWMWINDOWATTRIBUTE,
    DwmFlush, DwmSetWindowAttribute,
};
use windows::Win32::Graphics::Gdi::{
    CLEARTYPE_QUALITY, CLIP_DEFAULT_PRECIS, ClientToScreen, CreateBitmap, CreateFontW, CreateSolidBrush, DEFAULT_CHARSET, DeleteObject,
    FW_NORMAL, GetDC, GetMonitorInfoW, HBITMAP, HBRUSH, HDC, HFONT, InvalidateRect, MONITOR_DEFAULTTONEAREST, MONITORINFO,
    MonitorFromPoint, OUT_DEFAULT_PRECIS, ReleaseDC, SelectObject, SetBkColor, SetBkMode, SetTextColor, TRANSPARENT, TextOutW,
    UpdateWindow, ValidateRect,
};
use windows::Win32::System::DataExchange::{CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalUnlock};
use windows::Win32::System::Ole::{CF_HDROP, CF_UNICODETEXT, CLIPBOARD_FORMAT};
use windows::Win32::UI::Controls::{EM_GETSEL, EM_REPLACESEL, EM_SETLIMITTEXT, EM_SETSEL, WM_MOUSELEAVE};
use windows::Win32::UI::HiDpi::{GetDpiForMonitor, GetDpiForSystem, MDT_EFFECTIVE_DPI};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetFocus, GetKeyState, MOD_NOREPEAT, RegisterHotKey, ReleaseCapture, SetCapture, SetFocus, TME_LEAVE, TRACKMOUSEEVENT, TrackMouseEvent,
    UnregisterHotKey, VK_CONTROL, VK_LWIN, VK_MENU, VK_RWIN, VK_SHIFT,
};
use windows::Win32::UI::Shell::{
    DefSubclassProc, NIF_ICON, NIF_INFO, NIF_MESSAGE, NIF_SHOWTIP, NIF_TIP, NIIF_NONE, NIM_ADD, NIM_DELETE, NIM_MODIFY,
    NIN_BALLOONUSERCLICK, NOTIFYICONDATAW, SetWindowSubclass, Shell_NotifyIconW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AllowSetForegroundWindow, CS_DBLCLKS, CS_DROPSHADOW, CreateCaret, CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW,
    EN_CHANGE, ES_AUTOHSCROLL, FindWindowW, GetCaretPos, GetClientRect, GetCursorPos, GetForegroundWindow, GetMessageW,
    GetWindowTextLengthW, GetWindowTextW, HICON, HWND_TOPMOST, ICON_BIG, ICON_SMALL, IDC_ARROW, IDI_APPLICATION, IMAGE_ICON, KillTimer,
    LR_DEFAULTCOLOR, LoadCursorW, LoadIconW, LoadImageW, MSG, PostMessageW, PostQuitMessage, RegisterClassExW, RegisterWindowMessageW,
    SC_KEYMENU, SPI_GETCARETWIDTH, SPI_GETWHEELSCROLLLINES, SW_HIDE, SW_SHOW, SW_SHOWNOACTIVATE, SWP_NOACTIVATE, SWP_NOZORDER,
    SendMessageW, SetCaretPos, SetForegroundWindow, SetTimer, SetWindowPos, SetWindowTextW, ShowCaret, ShowWindow, SystemParametersInfoW,
    TPM_NONOTIFY, TPM_RETURNCMD, TPM_RIGHTBUTTON, TrackPopupMenu, TranslateMessage, WA_INACTIVE, WINDOW_EX_STYLE, WINDOW_STYLE,
    WM_ACTIVATE, WM_APP, WM_CAPTURECHANGED, WM_CHAR, WM_CLOSE, WM_COMMAND, WM_CTLCOLOREDIT, WM_DPICHANGED, WM_ERASEBKGND, WM_HOTKEY,
    WM_KEYDOWN, WM_LBUTTONDBLCLK, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_NULL, WM_PAINT, WM_PRINTCLIENT,
    WM_RBUTTONUP, WM_SETFOCUS, WM_SETFONT, WM_SETICON, WM_SETTINGCHANGE, WM_SYSCHAR, WM_SYSCOLORCHANGE, WM_SYSCOMMAND, WM_SYSKEYDOWN,
    WM_THEMECHANGED, WM_TIMER, WM_VSCROLL, WM_XBUTTONUP, WNDCLASSEXW, WS_CHILD, WS_CLIPCHILDREN, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP,
    WS_VISIBLE,
};
use windows::core::{HSTRING, PCWSTR, w};

use crate::draw::{Canvas, Color, Rect, Renderer};
use crate::hotkey::Hotkey;
use crate::look::{is_at_least, text_scale};
use crate::menu::{Menu, MenuItem};
use crate::speech::Speech;
use crate::wide;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Key {
    Up,
    Down,
    PageUp,
    PageDown,
    Home,
    End,
    Enter,
    Escape,
    Tab,
    /// The key that opens menus.
    Menu,
    /// Alt and the left arrow, or the mouse button for it.
    Back,
    Function(u8),
    /// A letter, digit or comma together with the control key.
    Letter(char),
}

/// Which other keys are held down.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Keys {
    pub control: bool,
    pub shift: bool,
    pub alt: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Event {
    Paint,
    /// The text in the box is another one.
    Text,
    Key(Key, Keys),
    /// The key combination that works everywhere.
    Hotkey,
    /// The combination pressed after [`Ui::record`], or none if the user gave up.
    Recorded(Option<Hotkey>),
    MouseMove(f32, f32),
    MouseLeave,
    Press {
        x: f32,
        y: f32,
        is_double: bool,
    },
    /// The button was released here, or Windows has ended the click for another reason.
    Release(Option<(f32, f32)>),
    RightClick(f32, f32),
    /// Lines to move down.
    Wheel(f32),
    /// Another window is in use now.
    Deactivated,
    Timer(u32),
    /// Somebody has called [`Waker::wake`].
    Wake,
    /// The user wants to see the window: they have started the program again, or clicked on a notification.
    Show,
    /// The icon next to the clock was clicked, with the right button or not. The second click of a double click is
    /// an [`Event::Show`] instead.
    TrayClick(bool),
    /// The user may have changed the colours of Windows.
    Theme,
    Close,
    /// The installer wants the program to end.
    Quit,
}

/// Why [`run`] has returned.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ended {
    Quit,
    /// Handling an event has panicked, so nothing can be relied on any more.
    Crashed,
}

const WAKE: u32 = WM_APP + 1;
const TRAY: u32 = WM_APP + 2;
const SHOW: u32 = WM_APP + 3;
const QUIT: u32 = WM_APP + 4;
const CRASH: u32 = WM_APP + 5;
/// The only hotkey, the only icon next to the clock, and the icon of the program.
const ID: i32 = 1;
/// The timer for trying again to show the icon next to the clock. The program has none with this number.
const TRAY_AGAIN: u32 = 0x5259;
/// Nobody types more, but somebody could paste a book.
const LONGEST_TEXT: usize = 1_000;

/// Makes the window do something from another thread.
#[derive(Clone, Copy, Debug)]
pub struct Waker(isize);

impl Waker {
    /// Causes an [`Event::Wake`].
    pub fn wake(&self) {
        self.post(WAKE);
    }

    /// Ends the window as [`Ended::Crashed`], because another thread cannot go on.
    pub fn crash(&self) {
        self.post(CRASH);
    }

    fn post(&self, message: u32) {
        // SAFETY: only posts a message. If the window is gone, nothing happens.
        let _ = unsafe { PostMessageW(Some(HWND(self.0 as *mut c_void)), message, WPARAM(0), LPARAM(0)) };
    }
}

type Handler = Box<dyn FnMut(&Ui, Event)>;

/// Colours of the text box and the frame.
#[derive(Clone, Copy, Debug, Default)]
struct Colors {
    text: COLORREF,
    background: COLORREF,
    hint: COLORREF,
    caret: COLORREF,
}

/// The window with its text box.
pub struct Ui {
    window: HWND,
    /// Its text is the name of the text box.
    label: HWND,
    edit: HWND,
    renderer: RefCell<Renderer>,
    /// Taken out while an event is being handled.
    handler: RefCell<Option<Handler>>,
    waiting: RefCell<VecDeque<Event>>,
    has_crashed: Cell<bool>,
    /// Width and height in units of 1/96 inch.
    size: Cell<(f32, f32)>,
    /// Pixels for each such unit, and what the monitor says about it.
    scale: Cell<f32>,
    monitor_dpi: Cell<u32>,
    edit_place: Cell<Rect>,
    font: Cell<HFONT>,
    font_size: Cell<f32>,
    colors: Cell<Colors>,
    brush: Cell<HBRUSH>,
    caret: Cell<HBITMAP>,
    /// Shown while the text box is empty.
    hint: RefCell<Vec<u16>>,
    is_visible: Cell<bool>,
    is_pressed: Cell<bool>,
    is_tracking_mouse: Cell<bool>,
    is_recording: Cell<bool>,
    /// The user has selected something in the text box, and nothing else since then.
    is_selection_meant: Cell<bool>,
    /// The character that belongs to a key that was handled must not get into the text box.
    swallow: Cell<bool>,
    hotkey: Cell<Option<Hotkey>>,
    /// The text of the icon next to the clock, the icon, and how often the taskbar was told about it.
    tray: RefCell<Option<String>>,
    tray_icon: Cell<HICON>,
    tray_tries: Cell<u32>,
    /// That icon was clicked twice, and the button is still down.
    is_tray_double: Cell<bool>,
    speech: Speech,
    /// Sent by the taskbar when it starts again and has forgotten all icons.
    taskbar_created: u32,
    /// Instead of the world outside.
    #[cfg(feature = "testing")]
    recorded: Option<RefCell<crate::testing::Recorded>>,
}

thread_local! {
    static CURRENT: RefCell<Option<Rc<Ui>>> = const { RefCell::new(None) };
}

fn current() -> Option<Rc<Ui>> {
    CURRENT.try_with(|current| current.try_borrow().ok()?.clone()).ok().flatten()
}

fn colorref(color: Color) -> COLORREF {
    COLORREF((color.0 & 0xFF) << 16 | color.0 & 0xFF00 | color.0 >> 16 & 0xFF)
}

/// Opens a hidden window, lets `start` make what handles its events, and returns when
/// [`Ui::quit`] is called.
pub fn run<H: FnMut(&Ui, Event) + 'static>(class: &str, title: &str, start: impl FnOnce(&Ui) -> H) -> io::Result<Ended> {
    let ui = Rc::new(open(class, title)?);
    CURRENT.with(|current| *current.borrow_mut() = Some(ui.clone()));
    let handler = start(&ui);
    *ui.handler.borrow_mut() = Some(Box::new(handler));
    ui.handle_waiting();
    let mut message = MSG::default();
    // SAFETY: the message is writable. These are the usual steps for each message.
    unsafe {
        while GetMessageW(&mut message, None, 0, 0).0 > 0 {
            let _ = TranslateMessage(&message);
            DispatchMessageW(&message);
        }
    }
    ui.hide();
    ui.set_tray(None);
    ui.set_hotkey(None);
    // It may own things that need the window.
    drop(ui.handler.borrow_mut().take());
    CURRENT.with(|current| *current.borrow_mut() = None);
    Ok(if ui.has_crashed.get() { Ended::Crashed } else { Ended::Quit })
}

fn open(class: &str, title: &str) -> io::Result<Ui> {
    let (class, title) = (wide(class), wide(title));
    // SAFETY: all texts end with a null, the structures are complete, and `procedure` has the right form.
    // The windows are used only by this thread.
    unsafe {
        let instance = GetModuleHandleW(None)?;
        // Windows 11 draws its own shadow around round corners.
        let shadow = if is_at_least(22_000) { Default::default() } else { CS_DROPSHADOW };
        let registered = RegisterClassExW(&WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            style: CS_DBLCLKS | shadow,
            lpfnWndProc: Some(procedure),
            hInstance: instance.into(),
            hCursor: LoadCursorW(None, IDC_ARROW)?,
            lpszClassName: PCWSTR(class.as_ptr()),
            ..Default::default()
        });
        if registered == 0 {
            return Err(io::Error::last_os_error());
        }
        let window = CreateWindowExW(
            WS_EX_TOOLWINDOW | WS_EX_TOPMOST,
            PCWSTR(class.as_ptr()),
            PCWSTR(title.as_ptr()),
            WS_POPUP | WS_CLIPCHILDREN,
            0,
            0,
            100,
            100,
            None,
            None,
            Some(instance.into()),
            None,
        )?;
        // This is never visible. Screen readers take its text as the name of the text box, because it comes
        // right before it.
        let label = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            w!("STATIC"),
            w!(""),
            WS_CHILD,
            0,
            0,
            0,
            0,
            Some(window),
            None,
            Some(instance.into()),
            None,
        )?;
        let edit = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            w!("EDIT"),
            w!(""),
            WS_CHILD | WS_VISIBLE | WINDOW_STYLE(ES_AUTOHSCROLL as u32),
            0,
            0,
            10,
            10,
            Some(window),
            None,
            Some(instance.into()),
            None,
        )?;
        if !SetWindowSubclass(edit, Some(edit_procedure), 1, 0).as_bool() {
            return Err(io::Error::other("cannot listen to the text box"));
        }
        SendMessageW(edit, EM_SETLIMITTEXT, Some(WPARAM(LONGEST_TEXT)), None);
        for (kind, pixels) in [(ICON_SMALL, 16), (ICON_BIG, 32)] {
            SendMessageW(window, WM_SETICON, Some(WPARAM(kind as usize)), Some(LPARAM(program_icon(pixels).0 as isize)));
        }
        Ok(Ui {
            window,
            label,
            edit,
            renderer: RefCell::new(Renderer::new(window)?),
            handler: RefCell::new(None),
            waiting: RefCell::default(),
            has_crashed: Cell::new(false),
            size: Cell::new((100.0, 100.0)),
            scale: Cell::new(1.0),
            monitor_dpi: Cell::new(96),
            edit_place: Cell::default(),
            font: Cell::default(),
            font_size: Cell::new(20.0),
            colors: Cell::default(),
            brush: Cell::default(),
            caret: Cell::default(),
            hint: RefCell::default(),
            is_visible: Cell::new(false),
            is_pressed: Cell::new(false),
            is_tracking_mouse: Cell::new(false),
            is_recording: Cell::new(false),
            is_selection_meant: Cell::new(false),
            swallow: Cell::new(false),
            hotkey: Cell::new(None),
            tray: RefCell::new(None),
            tray_icon: Cell::default(),
            tray_tries: Cell::new(0),
            is_tray_double: Cell::new(false),
            speech: Speech::of(window),
            taskbar_created: RegisterWindowMessageW(w!("TaskbarCreated")),
            #[cfg(feature = "testing")]
            recorded: None,
        })
    }
}

/// The icon of this program, or a general one while it has none.
pub(crate) fn program_icon(pixels: i32) -> HICON {
    // SAFETY: the number 1 names a resource. The few icons that are loaded live as long as the program.
    unsafe {
        let instance = GetModuleHandleW(None).unwrap_or_default();
        let own = LoadImageW(Some(instance.into()), PCWSTR(ID as usize as *const u16), IMAGE_ICON, pixels, pixels, LR_DEFAULTCOLOR);
        own.map(|icon| HICON(icon.0)).or_else(|_| LoadIconW(None, IDI_APPLICATION)).unwrap_or_default()
    }
}

/// Sends a message to the window of another running copy of the program.
fn tell_other(class: &str, message: u32) -> bool {
    /// Any process.
    const ANY: u32 = u32::MAX;
    let class = wide(class);
    // SAFETY: the name ends with a null, and only a message is posted.
    unsafe {
        let Ok(window) = FindWindowW(PCWSTR(class.as_ptr()), PCWSTR::null()) else { return false };
        // The user has just started this program, so it may give away the right to be in front.
        let _ = AllowSetForegroundWindow(ANY);
        PostMessageW(Some(window), message, WPARAM(0), LPARAM(0)).is_ok()
    }
}

/// Shows the window of the running copy of the program. Returns whether there is one.
pub fn wake_other(class: &str) -> bool {
    tell_other(class, SHOW)
}

/// Asks the running copy of the program to end. Returns whether there is one.
pub fn quit_other(class: &str) -> bool {
    tell_other(class, QUIT)
}

impl Ui {
    /// Opens a window for tests, which is never shown. See `testing`.
    #[cfg(feature = "testing")]
    pub fn for_tests(scale: f32) -> Rc<Self> {
        use std::sync::atomic::{AtomicU32, Ordering::Relaxed};
        static COUNT: AtomicU32 = AtomicU32::new(0);
        let class = format!("RustySeek test {}", COUNT.fetch_add(1, Relaxed));
        let mut ui = open(&class, "test").expect("tests can open windows");
        ui.recorded = Some(RefCell::default());
        ui.scale.set(scale);
        let ui = Rc::new(ui);
        CURRENT.with(|current| *current.borrow_mut() = Some(ui.clone()));
        ui
    }

    /// Everything that would have left the window of a test.
    #[cfg(feature = "testing")]
    pub fn recorded(&self) -> std::cell::RefMut<'_, crate::testing::Recorded> {
        self.recorded.as_ref().expect("only in tests").borrow_mut()
    }

    #[cfg(feature = "testing")]
    pub(crate) fn take_waiting(&self) -> Option<Event> {
        self.waiting.borrow_mut().pop_front()
    }

    #[cfg(feature = "testing")]
    pub(crate) fn memory(&self) -> std::cell::RefMut<'_, Option<crate::memory::Memory>> {
        std::cell::RefMut::map(self.renderer.borrow_mut(), |renderer| &mut renderer.memory)
    }

    #[cfg(feature = "testing")]
    pub(crate) fn text_place(&self) -> Rect {
        self.edit_place.get()
    }

    #[cfg(feature = "testing")]
    pub(crate) fn window(&self) -> HWND {
        self.window
    }

    #[cfg(feature = "testing")]
    pub(crate) fn edit(&self) -> HWND {
        self.edit
    }

    pub(crate) fn is_test(&self) -> bool {
        #[cfg(feature = "testing")]
        return self.recorded.is_some();
        #[cfg(not(feature = "testing"))]
        false
    }

    /// See [`is_playing`](crate::game::is_playing).
    fn is_playing(&self) -> bool {
        #[cfg(feature = "testing")]
        if let Some(recorded) = &self.recorded {
            return recorded.borrow().is_playing;
        }
        crate::game::is_playing()
    }

    /// Whether pictures stay in memory because this is a test.
    fn is_secret(&self) -> bool {
        #[cfg(feature = "testing")]
        return self.recorded.as_ref().is_some_and(|recorded| !recorded.borrow().is_real);
        #[cfg(not(feature = "testing"))]
        false
    }

    // Events.

    fn handle(&self, event: Event) {
        let is_known = matches!(event, Event::Paint | Event::Wake | Event::Text | Event::Theme) && self.waiting.borrow().contains(&event);
        if !is_known {
            self.waiting.borrow_mut().push_back(event);
        }
        self.handle_waiting();
    }

    /// Does nothing while an event is being handled. Whoever does that comes back here.
    fn handle_waiting(&self) {
        while !self.has_crashed.get() {
            let Ok(mut place) = self.handler.try_borrow_mut() else { return };
            let Some(mut handler) = place.take() else { return };
            drop(place);
            let event = self.waiting.borrow_mut().pop_front();
            let is_last = event.is_none();
            // Windows has called this function, and a panic must not go through Windows.
            let result = catch_unwind(AssertUnwindSafe(|| {
                if let Some(event) = event {
                    handler(self, event);
                }
            }));
            if result.is_err() {
                self.has_crashed.set(true);
                self.quit();
                // Whatever state it is in, nobody looks at it again.
                return std::mem::forget(handler);
            }
            *self.handler.borrow_mut() = Some(handler);
            if is_last {
                return;
            }
        }
    }

    pub fn waker(&self) -> Waker {
        Waker(self.window.0 as isize)
    }

    pub fn quit(&self) {
        #[cfg(feature = "testing")]
        if let Some(recorded) = &self.recorded {
            recorded.borrow_mut().has_quit = true;
            return;
        }
        // SAFETY: takes a number.
        unsafe { PostQuitMessage(0) };
    }

    // Size and place.

    fn pixels(&self, length: f32) -> i32 {
        (length * self.scale.get()).round() as i32
    }

    /// How many pixels a length of 1 has.
    pub fn scale(&self) -> f32 {
        self.scale.get()
    }

    /// The size of the window. It is made smaller together with everything in it if the monitor is too small.
    pub fn set_size(&self, width: f32, height: f32) {
        self.size.set((width, height));
    }

    /// Where the text box is, and the size of its text.
    pub fn place_text(&self, place: Rect, font_size: f32) {
        self.edit_place.set(place);
        self.font_size.set(font_size);
        self.arrange_text();
    }

    fn arrange_text(&self) {
        let place = self.edit_place.get();
        let family = self.renderer.borrow().family().clone();
        // SAFETY: the name ends with a null. The old font is deleted when the box uses the new one.
        unsafe {
            let height = -self.pixels(self.font_size.get());
            let (weight, charset) = (FW_NORMAL.0 as i32, DEFAULT_CHARSET);
            let (precision, clip, quality) = (OUT_DEFAULT_PRECIS, CLIP_DEFAULT_PRECIS, CLEARTYPE_QUALITY);
            let font = CreateFontW(height, 0, 0, 0, weight, 0, 0, 0, charset, precision, clip, quality, 0, &family);
            SendMessageW(self.edit, WM_SETFONT, Some(WPARAM(font.0 as usize)), Some(LPARAM(1)));
            let old = self.font.replace(font);
            if !old.is_invalid() {
                let _ = DeleteObject(old.into());
            }
            let (x, y) = (self.pixels(place.x), self.pixels(place.y));
            let (width, height) = (self.pixels(place.width), self.pixels(place.height));
            let _ = SetWindowPos(self.edit, None, x, y, width, height, SWP_NOZORDER | SWP_NOACTIVATE);
        }
        self.color_caret();
    }

    /// Shows the window on the monitor with the mouse, in front of everything, ready for typing.
    /// `draw` is called before anybody can see it.
    pub fn show(&self, draw: impl FnOnce(&Self)) {
        // Without this the last picture would be visible for a moment.
        self.set_attribute(DWMWA_CLOAK, 1);
        if self.is_test() {
            // It stays cloaked, far away from the screen, and another window keeps the keyboard. But the text
            // box draws itself only if its window counts as visible.
            // SAFETY: the window belongs to this thread.
            unsafe {
                let _ = SetWindowPos(self.window, None, -30_000, -30_000, 100, 100, SWP_NOZORDER | SWP_NOACTIVATE);
                let _ = ShowWindow(self.window, SW_SHOWNOACTIVATE);
            }
            self.is_visible.set(true);
            return draw(self);
        }
        self.place();
        // SAFETY: the windows belong to this thread.
        unsafe {
            let _ = ShowWindow(self.window, SW_SHOW);
            self.is_visible.set(true);
            draw(self);
            // The text box draws itself. In the first picture its place would be empty.
            let _ = UpdateWindow(self.edit);
            self.set_attribute(DWMWA_CLOAK, 0);
            // Windows allows this right after the hotkey or a click.
            let _ = SetForegroundWindow(self.window);
            let _ = SetFocus(Some(self.edit));
        }
    }

    /// Returns when everything drawn until now is on the screen, for measuring.
    pub fn wait_for_screen(&self) {
        // SAFETY: takes no arguments.
        let _ = unsafe { DwmFlush() };
    }

    /// Brings the visible window to the front.
    pub fn activate(&self) {
        if !self.is_test() {
            // SAFETY: the windows belong to this thread.
            unsafe {
                let _ = SetForegroundWindow(self.window);
                let _ = SetFocus(Some(self.edit));
            }
        }
    }

    /// Whether the user is using this window and no other one.
    pub fn is_active(&self) -> bool {
        // SAFETY: takes no arguments.
        self.is_test() || unsafe { GetForegroundWindow() } == self.window
    }

    fn place(&self) {
        /// How much of the monitor the window may cover.
        const MOST: f32 = 0.96;
        let (width, height) = self.size.get();
        // SAFETY: all structures are writable and as large as stated.
        unsafe {
            let mut mouse = POINT::default();
            let _ = GetCursorPos(&mut mouse);
            let monitor = MonitorFromPoint(mouse, MONITOR_DEFAULTTONEAREST);
            let mut info = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
            let _ = GetMonitorInfoW(monitor, &mut info);
            let (mut dpi, mut other) = (96, 96);
            let _ = GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut dpi, &mut other);
            self.monitor_dpi.set(dpi);
            let RECT { left, top, right, bottom } = info.rcWork;
            let room = ((right - left) as f32 / width).min((bottom - top) as f32 / height) * MOST;
            self.use_scale((dpi as f32 / 96.0 * text_scale()).min(room).max(0.5));
            let (width, height) = (self.pixels(width), self.pixels(height));
            let x = left + (right - left - width) / 2;
            let y = top + (bottom - top - height) * 2 / 5;
            let _ = SetWindowPos(self.window, Some(HWND_TOPMOST), x, y, width, height, SWP_NOACTIVATE);
        }
    }

    fn use_scale(&self, scale: f32) {
        if self.scale.replace(scale) != scale {
            self.arrange_text();
        }
    }

    pub fn hide(&self) {
        self.is_visible.set(false);
        self.is_recording.set(false);
        if self.is_pressed.replace(false) {
            // SAFETY: takes no arguments. Otherwise the hidden window would keep the mouse until the button is released.
            let _ = unsafe { ReleaseCapture() };
        }
        // SAFETY: the window belongs to this thread.
        let _ = unsafe { ShowWindow(self.window, SW_HIDE) };
        self.forget_deactivation();
    }

    /// That the window was left does not matter any more. Otherwise it would hide right after it was shown again.
    fn forget_deactivation(&self) {
        self.waiting.borrow_mut().retain(|event| *event != Event::Deactivated);
    }

    pub fn is_visible(&self) -> bool {
        self.is_visible.get()
    }

    fn set_attribute(&self, attribute: DWMWINDOWATTRIBUTE, value: i32) {
        // SAFETY: the value is readable and has 4 bytes. Older versions of Windows refuse what they do not
        // know, which only changes how the window looks.
        let _ = unsafe { DwmSetWindowAttribute(self.window, attribute, (&raw const value).cast(), 4) };
    }

    // Drawing.

    /// Causes an [`Event::Paint`] when nothing else is to do.
    pub fn redraw(&self) {
        if self.is_test() {
            return self.handle(Event::Paint);
        }
        // SAFETY: the window belongs to this thread.
        let _ = unsafe { InvalidateRect(Some(self.window), None, false) };
    }

    /// Draws the window at once.
    pub fn paint(&self, mut action: impl FnMut(&mut Canvas)) {
        let (width, height) = self.size.get();
        let mut place = RECT { right: self.pixels(width), bottom: self.pixels(height), ..Default::default() };
        if !self.is_test() {
            // SAFETY: the rectangle is writable.
            let _ = unsafe { GetClientRect(self.window, &mut place) };
        }
        let size = (place.right.max(1) as u32, place.bottom.max(1) as u32);
        let mut renderer = self.renderer.borrow_mut();
        // If something was wrong with the surface, there is a new one the second time.
        let is_drawn = (0..2).any(|_| renderer.paint(size, self.scale.get(), &mut action).is_ok());
        if is_drawn && !self.is_secret() {
            renderer.show();
        }
    }

    /// Colours of the text box and the frame.
    pub fn set_colors(&self, is_dark: bool, text: Color, background: Color, hint: Color, caret: Color, border: Color) {
        let colors = Colors { text: colorref(text), background: colorref(background), hint: colorref(hint), caret: colorref(caret) };
        self.colors.set(colors);
        // SAFETY: the old brush is deleted when nobody uses it any more.
        unsafe {
            let old = self.brush.replace(CreateSolidBrush(colors.background));
            if !old.is_invalid() {
                let _ = DeleteObject(old.into());
            }
            let _ = InvalidateRect(Some(self.edit), None, true);
        }
        self.set_attribute(DWMWA_USE_IMMERSIVE_DARK_MODE, is_dark.into());
        self.set_attribute(DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_ROUND.0);
        self.set_attribute(DWMWA_BORDER_COLOR, colorref(border).0 as i32);
        self.color_caret();
    }

    /// Gives the cursor in the text box another colour than black or white. It can only invert what is below
    /// it, so its picture has the difference to the background.
    fn color_caret(&self) {
        // SAFETY: the text box belongs to this thread. The picture has 4 bytes for each pixel, and the old one
        // is deleted when the new one is in use. The number is writable.
        unsafe {
            if GetFocus() != self.edit {
                return;
            }
            let Colors { background, caret, .. } = self.colors.get();
            let difference = background.0 ^ caret.0;
            // Blue is the first byte here, but the last one there.
            let pixel = (difference & 0xFF) << 16 | difference & 0xFF00 | difference >> 16 & 0xFF;
            // Some people need a wide one.
            let mut chosen = 1u32;
            let _ = SystemParametersInfoW(SPI_GETCARETWIDTH, 0, Some((&raw mut chosen).cast()), Default::default());
            let (width, height) = (self.pixels(2.0).max(2).max(chosen.min(20) as i32), self.pixels(self.font_size.get() * 1.3));
            let pixels = vec![pixel; (width * height) as usize];
            let bitmap = CreateBitmap(width, height, 1, 32, Some(pixels.as_ptr().cast()));
            let mut place = POINT::default();
            if !bitmap.is_invalid() && GetCaretPos(&mut place).is_ok() && CreateCaret(self.edit, Some(bitmap), 0, 0).is_ok() {
                let _ = SetCaretPos(place.x, place.y);
                let _ = ShowCaret(Some(self.edit));
                let old = self.caret.replace(bitmap);
                if !old.is_invalid() {
                    let _ = DeleteObject(old.into());
                }
            } else {
                let _ = DeleteObject(bitmap.into());
            }
        }
    }

    // Text.

    pub fn text(&self) -> String {
        // SAFETY: the buffer has room for the text and a null.
        let units = unsafe {
            let mut units = vec![0u16; GetWindowTextLengthW(self.edit).max(0) as usize + 1];
            let length = GetWindowTextW(self.edit, &mut units).max(0) as usize;
            units.truncate(length);
            units
        };
        String::from_utf16_lossy(&units)
    }

    /// Replaces the text and puts the cursor behind it.
    pub fn set_text(&self, text: &str) {
        // SAFETY: the text ends with a null.
        let _ = unsafe { SetWindowTextW(self.edit, &HSTRING::from(text)) };
        let end = text.encode_utf16().count();
        self.select(end, end);
        self.redraw_text();
    }

    /// So that the next letter replaces the text. Copying still means the results.
    pub fn select_all(&self) {
        self.select(0, usize::MAX);
        self.is_selection_meant.set(false);
    }

    fn select(&self, start: usize, end: usize) {
        // SAFETY: only passes numbers.
        unsafe { SendMessageW(self.edit, EM_SETSEL, Some(WPARAM(start)), Some(LPARAM(end as isize))) };
    }

    fn selection(&self) -> (usize, usize) {
        let (mut start, mut end) = (0u32, 0u32);
        // SAFETY: both numbers are writable.
        unsafe {
            let (start, end) = (&raw mut start, &raw mut end);
            SendMessageW(self.edit, EM_GETSEL, Some(WPARAM(start as usize)), Some(LPARAM(end as isize)));
        }
        (start as usize, end as usize)
    }

    /// Shown while there is no text.
    pub fn set_hint(&self, hint: &str) {
        // SAFETY: the window belongs to this thread, and the text ends with a null.
        let _ = unsafe { SetWindowTextW(self.label, &HSTRING::from(hint)) };
        *self.hint.borrow_mut() = hint.encode_utf16().collect();
        self.redraw_text();
    }

    /// See [`in_other_layouts`](crate::in_other_layouts).
    pub fn in_other_layouts(&self, text: &str, kept: &[Range<usize>]) -> Vec<String> {
        #[cfg(feature = "testing")]
        if let Some(recorded) = &self.recorded {
            let others = recorded.borrow().layouts.get(text).cloned();
            return others.unwrap_or_default();
        }
        crate::in_other_layouts(text, kept)
    }

    /// See [`Hotkey::typed`].
    pub fn typed_by(&self, hotkey: Hotkey) -> Option<char> {
        #[cfg(feature = "testing")]
        if let Some(recorded) = &self.recorded {
            return recorded.borrow().typed.get(&hotkey).copied();
        }
        hotkey.typed()
    }

    /// Like typing a character, for measuring how long the answer takes.
    pub fn type_character(&self, character: char) {
        let mut units = [0; 2];
        self.swallow.set(false);
        for unit in character.encode_utf16(&mut units) {
            // SAFETY: only passes numbers.
            unsafe { SendMessageW(self.edit, WM_CHAR, Some(WPARAM(*unit as usize)), Some(LPARAM(1))) };
        }
    }

    fn delete_word(&self) {
        let (start, end) = self.selection();
        let units: Vec<u16> = self.text().encode_utf16().collect();
        let start = if start < end { start } else { start_of_word(&units, start) };
        self.select(start, end);
        // SAFETY: the empty text ends with a null.
        unsafe { SendMessageW(self.edit, EM_REPLACESEL, Some(WPARAM(1)), Some(LPARAM(w!("").as_ptr() as isize))) };
    }

    /// Has to be called when the text becomes empty or stops being so, because the box draws only what it
    /// knows.
    pub fn redraw_text(&self) {
        // SAFETY: the text box belongs to this thread.
        let _ = unsafe { InvalidateRect(Some(self.edit), None, true) };
    }

    fn draw_hint(&self, context: HDC) {
        // SAFETY: the context is valid according to the caller, and its font is put back.
        unsafe {
            let font = SelectObject(context, self.font.get().into());
            SetBkMode(context, TRANSPARENT);
            SetTextColor(context, self.colors.get().hint);
            // The cursor is at the very left and would cover the first letter.
            let _ = TextOutW(context, self.pixels(3.0), 0, &self.hint.borrow());
            SelectObject(context, font);
        }
    }

    // Everything outside of the window.

    /// Puts text on the clipboard.
    pub fn copy(&self, units: &[u16]) -> io::Result<()> {
        #[cfg(feature = "testing")]
        if let Some(recorded) = &self.recorded {
            recorded.borrow_mut().clipboard = Some(String::from_utf16_lossy(units));
            return Ok(());
        }
        let bytes = units.iter().chain([&0]).flat_map(|unit| unit.to_le_bytes());
        self.fill_clipboard(CF_UNICODETEXT, &bytes.collect::<Vec<u8>>())
    }

    /// Puts a file on the clipboard, as Explorer does, so that it can be pasted into a folder or a message.
    pub fn copy_file(&self, path: &[u16]) -> io::Result<()> {
        #[cfg(feature = "testing")]
        if let Some(recorded) = &self.recorded {
            recorded.borrow_mut().clipboard = Some(format!("file {}", String::from_utf16_lossy(path)));
            return Ok(());
        }
        // The header of `DROPFILES`: where the paths begin, a point and a flag that do not matter here, and that
        // the characters are wide. An empty path marks the end.
        let header = [20u32, 0, 0, 0, 1].into_iter().flat_map(u32::to_le_bytes);
        let bytes = header.chain(path.iter().chain([&0, &0]).flat_map(|unit| unit.to_le_bytes()));
        self.fill_clipboard(CF_HDROP, &bytes.collect::<Vec<u8>>())
    }

    fn fill_clipboard(&self, format: CLIPBOARD_FORMAT, bytes: &[u8]) -> io::Result<()> {
        struct Memory(HGLOBAL);

        impl Drop for Memory {
            fn drop(&mut self) {
                // SAFETY: only for memory that the clipboard has not taken.
                let _ = unsafe { GlobalFree(Some(self.0)) };
            }
        }

        // SAFETY: the memory has room for the bytes, and belongs to the clipboard after a successful call, but
        // to this function otherwise. The clipboard is closed in any case.
        unsafe {
            let owner = Memory(GlobalAlloc(GMEM_MOVEABLE, bytes.len())?);
            let memory = owner.0;
            let place = GlobalLock(memory).cast::<u8>();
            if place.is_null() {
                return Err(io::Error::last_os_error());
            }
            place.copy_from_nonoverlapping(bytes.as_ptr(), bytes.len());
            // Returns an error when the memory is not locked any more, which is the aim.
            let _ = GlobalUnlock(memory);
            let mut result = OpenClipboard(Some(self.window));
            // Other programs look at everything new on the clipboard, and nobody else can open it meanwhile.
            for _ in 0..5 {
                if result.is_ok() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(10));
                result = OpenClipboard(Some(self.window));
            }
            result?;
            let result = EmptyClipboard().and_then(|()| SetClipboardData(format.0.into(), Some(HANDLE(memory.0))));
            let _ = CloseClipboard();
            result.map(|_| std::mem::forget(owner)).map_err(io::Error::from)
        }
    }

    /// Lets a screen reader say something, if there is one.
    pub fn announce(&self, text: &str) {
        #[cfg(feature = "testing")]
        if let Some(recorded) = &self.recorded {
            recorded.borrow_mut().said = Some(text.into());
            return;
        }
        self.speech.say(text);
    }

    /// Changes the combination that causes an [`Event::Hotkey`]. Returns whether it is free.
    pub fn set_hotkey(&self, hotkey: Option<Hotkey>) -> bool {
        #[cfg(feature = "testing")]
        if let Some(recorded) = &self.recorded {
            let mut recorded = recorded.borrow_mut();
            recorded.hotkey = hotkey.filter(|key| !recorded.taken.contains(key));
            return recorded.hotkey == hotkey;
        }
        // SAFETY: only passes numbers.
        unsafe {
            if self.hotkey.take().is_some() {
                let _ = UnregisterHotKey(Some(self.window), ID);
            }
            let Some(hotkey) = hotkey else { return true };
            let is_free = RegisterHotKey(Some(self.window), ID, hotkey.modifiers() | MOD_NOREPEAT, hotkey.code.into()).is_ok();
            self.hotkey.set(is_free.then_some(hotkey));
            is_free
        }
    }

    /// The next combination of keys does nothing but become an [`Event::Recorded`].
    pub fn record(&self, is_on: bool) {
        self.is_recording.set(is_on);
    }

    /// Causes an [`Event::Hotkey`] as if the keys had been pressed, for measuring.
    pub fn press_hotkey(&self) {
        // SAFETY: only posts a message to the own window.
        let _ = unsafe { PostMessageW(Some(self.window), WM_HOTKEY, WPARAM(ID as usize), LPARAM(0)) };
    }

    /// Causes [`Event::Timer`] again and again, or not any more.
    pub fn set_timer(&self, id: u32, milliseconds: Option<u32>) {
        // SAFETY: only passes numbers.
        unsafe {
            match milliseconds {
                Some(milliseconds) => _ = SetTimer(Some(self.window), id as usize, milliseconds, None),
                None => _ = KillTimer(Some(self.window), id as usize),
            }
        }
    }

    /// Shows an icon next to the clock with this text.
    pub fn set_tray(&self, tip: Option<&str>) {
        #[cfg(feature = "testing")]
        if let Some(recorded) = &self.recorded {
            recorded.borrow_mut().tray = tip.map(String::from);
            return;
        }
        let was_there = self.tray.replace(tip.map(String::from)).is_some();
        self.tray_tries.set(0);
        if tip.is_some() {
            self.tell_taskbar(was_there);
        } else if was_there {
            self.set_timer(TRAY_AGAIN, None);
            // SAFETY: the structure is complete.
            let _ = unsafe { Shell_NotifyIconW(NIM_DELETE, &self.tray_data()) };
        }
    }

    /// Shows the icon next to the clock, or changes the one that may be there already. While Windows is starting, the
    /// taskbar can be too busy to answer, so this is tried again for three minutes.
    fn tell_taskbar(&self, may_exist: bool) {
        const PAUSE: u32 = if cfg!(feature = "testing") { 100 } else { 3_000 };
        const MOST_TRIES: u32 = 60;
        let mut data = self.tray_data();
        data.uFlags = NIF_ICON | NIF_MESSAGE | NIF_TIP | NIF_SHOWTIP;
        data.uCallbackMessage = TRAY;
        if self.tray_icon.get().is_invalid() {
            // SAFETY: takes no arguments. The clock is on the main monitor, unlike this window perhaps.
            let dpi = unsafe { GetDpiForSystem() };
            self.tray_icon.set(program_icon((16.0 * dpi as f32 / 96.0) as i32));
        }
        data.hIcon = self.tray_icon.get();
        fill(&mut data.szTip, self.tray.borrow().as_deref().unwrap_or_default());
        // SAFETY: the structure is complete.
        let tell = |what| unsafe { Shell_NotifyIconW(what, &data) }.as_bool();
        let is_there = may_exist && tell(NIM_MODIFY) || tell(NIM_ADD);
        self.tray_tries.set(self.tray_tries.get() + 1);
        self.set_timer(TRAY_AGAIN, (!is_there && self.tray_tries.get() < MOST_TRIES).then_some(PAUSE));
    }

    /// Tells the user something while the window is hidden.
    pub fn notify(&self, title: &str, text: &str) {
        #[cfg(feature = "testing")]
        if let Some(recorded) = &self.recorded {
            recorded.borrow_mut().notes.push(format!("{title}: {text}"));
            return;
        }
        let mut data = self.tray_data();
        data.uFlags = NIF_INFO;
        data.dwInfoFlags = NIIF_NONE;
        fill(&mut data.szInfoTitle, title);
        fill(&mut data.szInfo, text);
        // SAFETY: the structure is complete.
        let _ = unsafe { Shell_NotifyIconW(NIM_MODIFY, &data) };
    }

    fn tray_data(&self) -> NOTIFYICONDATAW {
        NOTIFYICONDATAW { cbSize: size_of::<NOTIFYICONDATAW>() as u32, hWnd: self.window, uID: ID as u32, ..Default::default() }
    }

    /// Shows a menu at a place in the window, or at the mouse, and returns what was chosen.
    pub fn menu(&self, items: &[MenuItem], at: Option<(f32, f32)>) -> Option<u32> {
        #[cfg(feature = "testing")]
        if let Some(recorded) = &self.recorded {
            let mut recorded = recorded.borrow_mut();
            recorded.menus.push(items.to_vec());
            return recorded.answers.pop_front();
        }
        let menu = Menu::new(items)?;
        let mut place = POINT::default();
        // SAFETY: the menu exists until the end, and the point is writable.
        let chosen = unsafe {
            match at {
                Some((x, y)) => {
                    place = POINT { x: self.pixels(x), y: self.pixels(y) };
                    let _ = ClientToScreen(self.window, &mut place);
                }
                None => {
                    let _ = GetCursorPos(&mut place);
                }
            }
            let before = GetForegroundWindow();
            // Otherwise the menu would stay when the user clicks somewhere else.
            let _ = SetForegroundWindow(self.window);
            let flags = TPM_RETURNCMD | TPM_NONOTIFY | TPM_RIGHTBUTTON;
            let chosen = TrackPopupMenu(menu.0, flags, place.x, place.y, None, self.window, None);
            let _ = PostMessageW(Some(self.window), WM_NULL, WPARAM(0), LPARAM(0));
            // Nobody should type into a window that cannot be seen.
            if chosen.0 == 0 && !self.is_visible() && GetForegroundWindow() == self.window {
                let _ = SetForegroundWindow(before);
            }
            chosen
        };
        (chosen.0 > 0).then_some(chosen.0 as u32)
    }
}

impl Drop for Ui {
    fn drop(&mut self) {
        // SAFETY: the window was made by this thread, and nobody uses it or the other objects any more.
        unsafe {
            let _ = DestroyWindow(self.window);
            let _ = DeleteObject(self.font.get().into());
            let _ = DeleteObject(self.brush.get().into());
            let _ = DeleteObject(self.caret.get().into());
        }
    }
}

/// Copies text into a field, as much as fits, with a null at the end.
fn fill(field: &mut [u16], text: &str) {
    let room = field.len() - 1;
    let mut at = 0;
    for character in text.chars() {
        let mut units = [0; 2];
        let units = character.encode_utf16(&mut units);
        if at + units.len() > room {
            break;
        }
        field[at..at + units.len()].copy_from_slice(units);
        at += units.len();
    }
    field[at..].fill(0);
}

/// Where the word before the cursor begins, together with the spaces after it.
fn start_of_word(units: &[u16], cursor: usize) -> usize {
    let is_space = |unit: &u16| *unit == u16::from(b' ');
    let before = &units[..cursor.min(units.len())];
    let end = before.iter().rposition(|unit| !is_space(unit)).map_or(0, |at| at + 1);
    before[..end].iter().rposition(is_space).map_or(0, |at| at + 1)
}

fn is_down(key: u16) -> bool {
    // SAFETY: only passes a number.
    unsafe { GetKeyState(key.into()) < 0 }
}

fn held() -> Keys {
    Keys { control: is_down(VK_CONTROL.0), shift: is_down(VK_SHIFT.0), alt: is_down(VK_MENU.0) }
}

/// Which keys are for the window and not for the text box. `is_repeated` while a key is held down.
fn key_for_window(code: usize, held: Keys, has_selection: bool, is_repeated: bool) -> Option<Key> {
    let control = held.control && !held.alt;
    // The right Alt key types characters in many languages, and looks like both.
    let only_alt = held.alt && !held.control;
    Some(match code {
        0x26 => Key::Up,
        0x28 => Key::Down,
        0x21 => Key::PageUp,
        0x22 => Key::PageDown,
        0x24 if control => Key::Home,
        0x23 if control => Key::End,
        _ => return once(code, held, control, only_alt, has_selection).map(|key| if is_repeated { Key::Function(0) } else { key }),
    })
}

/// Keys that must not do the same again and again while they are held down.
fn once(code: usize, held: Keys, control: bool, only_alt: bool, has_selection: bool) -> Option<Key> {
    Some(match code {
        0x0D => Key::Enter,
        0x1B => Key::Escape,
        0x09 => Key::Tab,
        0x5D => Key::Menu,
        0x79 if held.shift => Key::Menu,
        0x25 if only_alt => Key::Back,
        0x70..=0x7B if !held.alt => Key::Function((code - 0x6F) as u8),
        // These work in every text box: all, copy, paste, cut, undo.
        0x43 if control && has_selection && !held.shift => return None,
        0x41 | 0x56 | 0x58 | 0x5A if control => return None,
        0x30..=0x39 | 0x41..=0x5A if control => Key::Letter(code as u8 as char),
        0xBC if control => Key::Letter(','),
        _ => return None,
    })
}

fn low(value: isize) -> i32 {
    i32::from(value as i16)
}

fn high(value: isize) -> i32 {
    i32::from((value >> 16) as i16)
}

/// How many lines to move for a turn of the wheel, as the user has chosen in Windows.
fn wheel_lines(wparam: WPARAM) -> f32 {
    let mut lines = 3u32;
    // SAFETY: the number is writable and has 4 bytes.
    let _ = unsafe { SystemParametersInfoW(SPI_GETWHEELSCROLLLINES, 0, Some((&raw mut lines).cast()), Default::default()) };
    // The largest number means a whole page.
    -(high(wparam.0 as isize) as f32) / 120.0 * lines.min(10) as f32
}

/// Called by Windows for each message to the window.
///
/// # Safety
/// Only Windows may call this, with the parameters that belong to the message.
unsafe extern "system" fn procedure(window: HWND, message: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    // SAFETY: passes on what Windows has passed to this function.
    let default = || unsafe { DefWindowProcW(window, message, wparam, lparam) };
    let Some(ui) = current() else { return default() };
    let at = || (low(lparam.0) as f32 / ui.scale(), high(lparam.0) as f32 / ui.scale());
    match message {
        WM_PAINT => {
            // SAFETY: the window belongs to this thread. Without this the message would come again at once.
            let _ = unsafe { ValidateRect(Some(window), None) };
            ui.handle(Event::Paint);
        }
        WM_ERASEBKGND => return LRESULT(1),
        WM_CTLCOLOREDIT => {
            let colors = ui.colors.get();
            let context = HDC(wparam.0 as *mut c_void);
            // SAFETY: Windows passes a context for this message.
            unsafe {
                SetTextColor(context, colors.text);
                SetBkColor(context, colors.background);
            }
            return LRESULT(ui.brush.get().0 as isize);
        }
        WM_COMMAND if (wparam.0 >> 16) as u32 == EN_CHANGE => ui.handle(Event::Text),
        WM_HOTKEY if ui.is_visible() || !ui.is_playing() => ui.handle(Event::Hotkey),
        WM_HOTKEY => {}
        // It may have come although the answer was too late.
        WM_TIMER if wparam.0 == TRAY_AGAIN as usize => ui.tell_taskbar(true),
        WM_TIMER => ui.handle(Event::Timer(wparam.0 as u32)),
        WAKE => ui.handle(Event::Wake),
        SHOW => ui.handle(Event::Show),
        QUIT => ui.handle(Event::Quit),
        CRASH => {
            ui.has_crashed.set(true);
            ui.quit();
        }
        TRAY => match lparam.0 as u32 {
            WM_LBUTTONDBLCLK => ui.is_tray_double.set(true),
            WM_LBUTTONUP if ui.is_tray_double.take() => ui.handle(Event::Show),
            WM_LBUTTONUP => ui.handle(Event::TrayClick(false)),
            WM_RBUTTONUP => ui.handle(Event::TrayClick(true)),
            NIN_BALLOONUSERCLICK => ui.handle(Event::Show),
            _ => {}
        },
        WM_MOUSEMOVE => {
            // In a test the mouse is somewhere else.
            if !ui.is_test() && !ui.is_tracking_mouse.replace(true) {
                let size = size_of::<TRACKMOUSEEVENT>() as u32;
                let mut track = TRACKMOUSEEVENT { cbSize: size, dwFlags: TME_LEAVE, hwndTrack: window, dwHoverTime: 0 };
                // SAFETY: the structure is complete.
                let _ = unsafe { TrackMouseEvent(&mut track) };
            }
            let (x, y) = at();
            ui.handle(Event::MouseMove(x, y));
        }
        WM_MOUSELEAVE => {
            ui.is_tracking_mouse.set(false);
            ui.handle(Event::MouseLeave);
        }
        WM_LBUTTONDOWN | WM_LBUTTONDBLCLK => {
            ui.is_pressed.set(true);
            ui.is_selection_meant.set(false);
            // SAFETY: the window belongs to this thread.
            unsafe { SetCapture(window) };
            let (x, y) = at();
            ui.handle(Event::Press { x, y, is_double: message == WM_LBUTTONDBLCLK });
        }
        WM_LBUTTONUP => {
            if ui.is_pressed.replace(false) {
                // SAFETY: takes no arguments.
                let _ = unsafe { ReleaseCapture() };
                ui.handle(Event::Release(Some(at())));
            }
        }
        WM_CAPTURECHANGED => {
            if ui.is_pressed.replace(false) {
                ui.handle(Event::Release(None));
            }
        }
        WM_RBUTTONUP => {
            let (x, y) = at();
            ui.handle(Event::RightClick(x, y));
        }
        // The first of the two extra buttons.
        WM_XBUTTONUP if wparam.0 >> 16 == 1 => ui.handle(Event::Key(Key::Back, Keys::default())),
        WM_MOUSEWHEEL => ui.handle(Event::Wheel(wheel_lines(wparam))),
        // Touching the screen and moving the finger becomes this.
        WM_VSCROLL if wparam.0 & 0xFFFF <= 1 => ui.handle(Event::Wheel(if wparam.0 & 1 == 0 { -1.0 } else { 1.0 })),
        WM_ACTIVATE if wparam.0 as u32 & 0xFFFF == WA_INACTIVE => ui.handle(Event::Deactivated),
        WM_ACTIVATE => {
            ui.forget_deactivation();
            // This would also bring the window to the front, where a test must not go.
            if !ui.is_test() {
                // SAFETY: the text box belongs to this thread.
                let _ = unsafe { SetFocus(Some(ui.edit)) };
            }
        }
        WM_SETTINGCHANGE => {
            // SAFETY: Windows passes a text that ends with a null, or nothing.
            let what = (lparam.0 != 0).then(|| unsafe { PCWSTR(lparam.0 as *const u16).to_string() });
            if what.is_some_and(|what| what.is_ok_and(|what| what == "Environment")) {
                crate::shell::refresh_environment();
            }
            ui.handle(Event::Theme);
            return default();
        }
        WM_SYSCOLORCHANGE | WM_THEMECHANGED => ui.handle(Event::Theme),
        WM_DPICHANGED => {
            // While the window is being placed this is known already.
            if ui.monitor_dpi.get() != wparam.0 as u32 & 0xFFFF && ui.is_visible() {
                ui.place();
                ui.redraw();
            }
        }
        // Without this, pressing Alt would wait for the key of a menu that does not exist.
        WM_SYSCOMMAND if wparam.0 as u32 & 0xFFF0 == SC_KEYMENU => {}
        WM_CLOSE => ui.handle(Event::Close),
        // The old icon is still there if only the size of everything has changed.
        _ if message == ui.taskbar_created => {
            let is_wanted = ui.tray.borrow().is_some();
            if is_wanted {
                ui.tray_tries.set(0);
                ui.tell_taskbar(true);
            }
        }
        _ => return default(),
    }
    LRESULT(0)
}

/// Called by Windows for each message to the text box, before the box itself.
///
/// # Safety
/// As for `procedure`.
unsafe extern "system" fn edit_procedure(window: HWND, message: u32, wparam: WPARAM, lparam: LPARAM, _: usize, _: usize) -> LRESULT {
    // SAFETY: passes on what Windows has passed to this function.
    let default = || unsafe { DefSubclassProc(window, message, wparam, lparam) };
    let Some(ui) = current() else { return default() };
    // SAFETY: the text box belongs to this thread.
    let is_empty = || unsafe { GetWindowTextLengthW(window) } == 0;
    match message {
        WM_KEYDOWN | WM_SYSKEYDOWN if ui.is_recording.get() => {
            ui.swallow.set(true);
            // Shift, Ctrl, Alt, Caps Lock, both Windows keys, and a key that belongs to an unfinished character.
            let is_waiting = matches!(wparam.0, 0x10..=0x12 | 0x14 | 0x5B | 0x5C | 0xA0..=0xA5 | 0xE5);
            if let Ok(code @ 8..=254) = u8::try_from(wparam.0)
                && !is_waiting
            {
                let Keys { control, shift, alt } = held();
                let key = Hotkey { control, alt, shift, win: is_down(VK_LWIN.0) || is_down(VK_RWIN.0), code };
                let is_escape = code == 0x1B && !(control || alt || key.win);
                ui.is_recording.set(false);
                ui.handle(Event::Recorded((!is_escape).then_some(key)));
            }
            return LRESULT(0);
        }
        WM_KEYDOWN | WM_SYSKEYDOWN => {
            let held = held();
            ui.swallow.set(false);
            // Backspace and the control key.
            if wparam.0 == 0x08 && held.control {
                ui.swallow.set(true);
                ui.delete_word();
                return LRESULT(0);
            }
            let (start, end) = ui.selection();
            let is_repeated = lparam.0 >> 30 & 1 != 0;
            let has_selection = start < end && ui.is_selection_meant.get();
            let key = key_for_window(wparam.0, held, has_selection, is_repeated);
            // Whoever holds Ctrl has not done anything yet.
            if !matches!(wparam.0, 0x10..=0x12 | 0x14 | 0x5B | 0x5C) {
                ui.is_selection_meant.set(key.is_none());
            }
            if let Some(key) = key {
                ui.swallow.set(true);
                if key != Key::Function(0) {
                    ui.handle(Event::Key(key, held));
                }
                return LRESULT(0);
            }
        }
        WM_LBUTTONDOWN | WM_LBUTTONDBLCLK => ui.is_selection_meant.set(true),
        WM_CHAR | WM_SYSCHAR if ui.swallow.get() => return LRESULT(0),
        WM_MOUSEWHEEL => {
            ui.handle(Event::Wheel(wheel_lines(wparam)));
            return LRESULT(0);
        }
        WM_PAINT => {
            let result = default();
            if is_empty() {
                // SAFETY: the context is released after it was used.
                unsafe {
                    let context = GetDC(Some(window));
                    ui.draw_hint(context);
                    ReleaseDC(Some(window), context);
                }
            }
            return result;
        }
        WM_PRINTCLIENT => {
            let result = default();
            if is_empty() {
                ui.draw_hint(HDC(wparam.0 as *mut c_void));
            }
            return result;
        }
        WM_SETFOCUS => {
            let result = default();
            ui.color_caret();
            return result;
        }
        _ => {}
    }
    default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    #[test]
    fn words_are_deleted_as_in_other_programs() {
        let start = |text: &str| start_of_word(&text.encode_utf16().collect::<Vec<_>>(), text.encode_utf16().count());
        assert_eq!([start("annual report"), start("annual   "), start("annual"), start("")], [7, 0, 0, 0]);
        assert_eq!(start_of_word(&[65, 32, 66], 9), 2);
    }

    #[test]
    fn keys_go_where_they_belong() {
        let none = Keys::default();
        let control = Keys { control: true, ..none };
        let of = |code, held| key_for_window(code, held, false, false);
        assert_eq!(of(0x26, none), Some(Key::Up));
        assert_eq!((of(0x48, control), of(0x48, none)), (Some(Key::Letter('H')), None));
        assert_eq!((of(0x43, control), key_for_window(0x43, control, true, false)), (Some(Key::Letter('C')), None));
        assert_eq!(key_for_window(0x43, Keys { shift: true, ..control }, true, false), Some(Key::Letter('C')), "the file");
        assert_eq!((of(0x56, control), of(0x24, none), of(0x24, control)), (None, None, Some(Key::Home)));
        // The right Alt key types characters in many languages.
        assert_eq!(of(0x45, Keys { control: true, alt: true, shift: false }), None);
        let alt = Keys { alt: true, ..none };
        assert_eq!((of(0x73, alt), of(0x73, none)), (None, Some(Key::Function(4))));
        assert_eq!((of(0x25, alt), of(0x25, none)), (Some(Key::Back), None));
        assert_eq!(of(0x79, Keys { shift: true, ..none }), Some(Key::Menu));
        // Holding Enter must not open a file again and again, but the arrows may move on.
        assert_eq!(key_for_window(0x0D, none, false, true), Some(Key::Function(0)));
        assert_eq!(key_for_window(0x28, none, false, true), Some(Key::Down));
        assert_eq!(key_for_window(0x41, none, false, true), None);
    }

    #[test]
    fn long_texts_are_cut_between_characters() {
        let mut field = [9u16; 5];
        fill(&mut field, "ab😀😀");
        assert_eq!(String::from_utf16_lossy(&field), "ab😀\0");
        fill(&mut field, "");
        assert_eq!(field, [0; 5]);
        assert_eq!(colorref(Color::solid(0x112233)).0, 0x332211);
    }

    const COLOR: Color = Color::solid(0x888888);

    /// Opens a real window without ever showing it.
    #[test]
    fn a_hidden_window_handles_events_in_order() {
        static SEEN: Mutex<Vec<String>> = Mutex::new(Vec::new());
        let see = |text: String| SEEN.lock().unwrap().push(text);
        let class = format!("RustySeek test {}", std::process::id());
        let ended = run(&class, "test", |ui| {
            ui.set_size(300.0, 200.0);
            ui.place_text(Rect::new(10.0, 10.0, 200.0, 30.0), 20.0);
            ui.set_colors(true, COLOR, COLOR, COLOR, COLOR, COLOR);
            let waker = ui.waker();
            std::thread::spawn(move || waker.wake());
            move |ui, event| match event {
                Event::Wake => {
                    see("wake".into());
                    // Both arrive only when this is over.
                    ui.type_character('ß');
                    ui.press_hotkey();
                    see("typed".into());
                }
                Event::Text => see(format!("text {}", ui.text())),
                Event::Hotkey => {
                    ui.set_text("annual report");
                    ui.delete_word();
                    see(ui.text());
                    ui.set_timer(7, Some(1));
                }
                Event::Timer(7) => {
                    ui.set_timer(7, None);
                    ui.quit();
                }
                Event::Paint | Event::Theme => {}
                other => see(format!("{other:?}")),
            }
        })
        .unwrap();
        assert_eq!(ended, Ended::Quit);
        assert_eq!(SEEN.lock().unwrap().join(", "), "wake, typed, text ß, annual , text annual ");
    }

    #[test]
    fn a_crash_ends_the_window_but_not_the_program() {
        let class = format!("RustySeek crash {}", std::process::id());
        let ended = run(&class, "test", |ui| {
            ui.press_hotkey();
            |_, event| assert_ne!(event, Event::Hotkey, "this panic belongs to the test")
        });
        assert_eq!(ended.unwrap(), Ended::Crashed);
    }
}
