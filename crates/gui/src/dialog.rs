//! A dialog of Windows with several pages, for the setup program. A program that uses it needs a manifest
//! that asks for version 6 of the common controls.

use std::cell::{Cell, RefCell};
use std::io;

use windows::Win32::Foundation::{HWND, LPARAM, S_FALSE, S_OK, WPARAM};
use windows::Win32::UI::Controls::{
    TASKDIALOG_BUTTON, TASKDIALOG_ELEMENTS, TASKDIALOG_FLAGS, TASKDIALOG_NOTIFICATIONS, TASKDIALOGCONFIG, TASKDIALOGCONFIG_0,
    TASKDIALOGCONFIG_1, TD_ERROR_ICON, TDE_CONTENT, TDF_ALLOW_DIALOG_CANCELLATION, TDF_CALLBACK_TIMER, TDF_SHOW_MARQUEE_PROGRESS_BAR,
    TDF_USE_HICON_FOOTER, TDF_USE_HICON_MAIN, TDM_CLICK_BUTTON, TDM_ENABLE_BUTTON, TDM_NAVIGATE_PAGE, TDM_SET_ELEMENT_TEXT,
    TDM_SET_PROGRESS_BAR_MARQUEE, TDN_BUTTON_CLICKED, TDN_CREATED, TDN_NAVIGATED, TDN_TIMER, TaskDialogIndirect,
};
use windows::Win32::UI::WindowsAndMessaging::{ICON_BIG, ICON_SMALL, SendMessageW, WM_SETICON};
use windows::core::{HRESULT, PCWSTR};

use crate::wide;
use crate::window::program_icon;

/// One page.
#[derive(Clone, Debug, Default)]
pub struct Page {
    pub heading: String,
    pub text: String,
    /// Small print.
    pub footer: String,
    /// The number and the text of each button. The first is the one that Enter presses.
    pub buttons: Vec<(i32, String)>,
    /// Something is being done, so the user has to wait and cannot close the dialog.
    pub is_busy: bool,
    pub is_error: bool,
}

/// The number for closing the dialog with Escape or its cross.
pub const CANCEL: i32 = 2;

pub enum Next {
    Stay,
    /// Changes the text of the page.
    Say(String),
    Show(Page),
    Close,
}

/// A page in the form that Windows wants, together with the texts it points to.
struct Raw {
    config: TASKDIALOGCONFIG,
    _texts: Vec<Vec<u16>>,
    _buttons: Vec<TASKDIALOG_BUTTON>,
    is_busy: bool,
}

struct State<'a> {
    title: &'a str,
    next: RefCell<&'a mut dyn FnMut(Option<i32>) -> Next>,
    /// All pages until now. Windows may look at the last one at any time.
    #[expect(clippy::vec_box, reason = "Windows has their addresses")]
    pages: RefCell<Vec<Box<Raw>>>,
    /// Texts that the dialog was told, for the same reason.
    said: RefCell<Vec<u16>>,
    is_closing: Cell<bool>,
}

/// Shows a dialog until `next` closes it. `next` gets the number of the button that was pressed, or
/// `None` again and again while a page is busy.
pub fn dialog(title: &str, first: Page, mut next: impl FnMut(Option<i32>) -> Next) -> io::Result<()> {
    let state =
        State { title, next: RefCell::new(&mut next), pages: RefCell::default(), said: RefCell::default(), is_closing: Cell::new(false) };
    let first = state.add(first);
    // SAFETY: the page and everything it points to live until the dialog is closed.
    unsafe { TaskDialogIndirect(first, None, None, None) }?;
    Ok(())
}

impl State<'_> {
    /// Keeps a page and returns where it is.
    fn add(&self, page: Page) -> *const TASKDIALOGCONFIG {
        let texts: Vec<Vec<u16>> = [self.title, &page.heading, &page.text, &page.footer]
            .into_iter()
            .chain(page.buttons.iter().map(|(_, text)| text.as_str()))
            .map(wide)
            .collect();
        let text = |at: usize| if texts[at].len() > 1 { PCWSTR(texts[at].as_ptr()) } else { PCWSTR::null() };
        let button = |(at, (number, _)): (usize, &(i32, String))| TASKDIALOG_BUTTON { nButtonID: *number, pszButtonText: text(4 + at) };
        let buttons: Vec<TASKDIALOG_BUTTON> = page.buttons.iter().enumerate().map(button).collect();
        let flags = if page.is_busy { TDF_CALLBACK_TIMER | TDF_SHOW_MARQUEE_PROGRESS_BAR } else { TDF_ALLOW_DIALOG_CANCELLATION };
        let (flags, icon) = if page.is_error {
            (flags, TASKDIALOGCONFIG_0 { pszMainIcon: TD_ERROR_ICON })
        } else {
            (flags | TDF_USE_HICON_MAIN, TASKDIALOGCONFIG_0 { hMainIcon: program_icon(48) })
        };
        let config = TASKDIALOGCONFIG {
            cbSize: size_of::<TASKDIALOGCONFIG>() as u32,
            dwFlags: TASKDIALOG_FLAGS(flags.0 | TDF_USE_HICON_FOOTER.0),
            pszWindowTitle: text(0),
            Anonymous1: icon,
            pszMainInstruction: text(1),
            pszContent: text(2),
            cButtons: buttons.len() as u32,
            pButtons: buttons.as_ptr(),
            nDefaultButton: page.buttons.first().map_or(CANCEL, |(number, _)| *number),
            Anonymous2: TASKDIALOGCONFIG_1::default(),
            pszFooter: text(3),
            pfCallback: Some(callback),
            lpCallbackData: std::ptr::from_ref(self) as isize,
            // The same for all pages, so that nothing jumps.
            cxWidth: 240,
            ..Default::default()
        };
        let raw = Box::new(Raw { config, _texts: texts, _buttons: buttons, is_busy: page.is_busy });
        let place = &raw const raw.config;
        self.pages.borrow_mut().push(raw);
        place
    }
}

/// Called by Windows while the dialog is open.
///
/// # Safety
/// Only Windows may call this. `data` is the state in [`dialog`], which waits for the dialog to close.
unsafe extern "system" fn callback(dialog: HWND, what: TASKDIALOG_NOTIFICATIONS, wparam: WPARAM, _: LPARAM, data: isize) -> HRESULT {
    // SAFETY: see above. It is only borrowed, also when Windows calls this again from inside.
    let state = unsafe { &*(data as *const State) };
    let send = |message: i32, wparam: usize, lparam: isize| {
        // SAFETY: the messages below get what they are documented to need, and it lives long enough.
        unsafe { SendMessageW(dialog, message as u32, Some(WPARAM(wparam)), Some(LPARAM(lparam))) };
    };
    let pressed = match what {
        TDN_CREATED | TDN_NAVIGATED => {
            // Windows forgets it after a page that cannot be closed.
            for (kind, pixels) in [(ICON_SMALL, 16), (ICON_BIG, 32)] {
                send(WM_SETICON as i32, kind as usize, program_icon(pixels).0 as isize);
            }
            if state.pages.borrow().last().is_some_and(|page| page.is_busy) {
                send(TDM_SET_PROGRESS_BAR_MARQUEE.0, 1, 0);
                // Something has to be there, but it must not be pressed.
                send(TDM_ENABLE_BUTTON.0, BUSY as usize, 0);
            }
            return S_OK;
        }
        TDN_TIMER => None,
        TDN_BUTTON_CLICKED if state.is_closing.get() => return S_OK,
        // Whatever sends this, the work has to come to its end.
        TDN_BUTTON_CLICKED if state.pages.borrow().last().is_some_and(|page| page.is_busy) => return S_FALSE,
        TDN_BUTTON_CLICKED => Some(wparam.0 as i32),
        _ => return S_OK,
    };
    // While it is thinking, Windows may still have something to say.
    let Ok(mut next) = state.next.try_borrow_mut() else { return S_FALSE };
    match next(pressed) {
        Next::Stay => {}
        Next::Say(text) => {
            *state.said.borrow_mut() = wide(&text);
            let place = state.said.borrow().as_ptr();
            let TASKDIALOG_ELEMENTS(content) = TDE_CONTENT;
            send(TDM_SET_ELEMENT_TEXT.0, content as usize, place as isize);
        }
        Next::Show(page) => {
            let place = state.add(page);
            send(TDM_NAVIGATE_PAGE.0, 0, place as isize);
        }
        Next::Close => {
            if pressed.is_some() {
                return S_OK;
            }
            state.is_closing.set(true);
            send(TDM_ENABLE_BUTTON.0, BUSY as usize, 1);
            send(TDM_CLICK_BUTTON.0, BUSY as usize, 0);
        }
    }
    S_FALSE
}

/// The only button of a page that is busy.
pub const BUSY: i32 = 100;
