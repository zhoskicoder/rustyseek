//! One window with a text box, drawn with Direct2D, and the functions of the Windows shell that a
//! search window needs. Everything offered here is safe to call.

pub mod dialog;
mod draw;
mod fault;
mod game;
mod hotkey;
mod look;
mod memory;
mod menu;
mod shell;
mod speech;
#[cfg(feature = "testing")]
mod testing;
mod window;

pub use draw::{Align, Canvas, Color, Font, Picture, Rect, Shorten};
pub use fault::restart_after_fault;
pub use hotkey::{Hotkey, in_other_layouts};
#[cfg(feature = "testing")]
pub use look::force_contrast;
pub use look::{Contrast, contrast, is_at_least, is_dark, text_scale, use_dark_menus, uses_24_hours};
pub use menu::MenuItem;
pub use shell::{App, Com, IconOf, Single, Verb, apps, icon, make_shortcut, message_box, open, reveal};
#[cfg(feature = "testing")]
pub use testing::Recorded;
pub use window::{Ended, Event, Key, Keys, Ui, Waker, quit_other, run, wake_other};

/// Ends with a null, as Windows expects it.
fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain([0]).collect()
}
